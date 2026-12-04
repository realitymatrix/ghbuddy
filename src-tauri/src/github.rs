//! GitHub API access with the user's `gh` login: the token comes from
//! `gh auth token` (asked once, asked again after a 401), and every call goes
//! straight to api.github.com (GraphQL for reads that span repos, REST for
//! diffs, reviews and Actions). The token never reaches the webview.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tauri::State;

use crate::error::{Error, Result};
use crate::shell;

const API: &str = "https://api.github.com";

pub struct GitHub {
    http: reqwest::Client,
    token: Mutex<Option<String>>,
    /// `gh` path from Settings (empty: find it).
    gh_path: Mutex<Option<String>>,
}

impl Default for GitHub {
    fn default() -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ghbuddy/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client");
        Self { http, token: Mutex::new(None), gh_path: Mutex::new(None) }
    }
}

impl GitHub {
    async fn token(&self) -> Result<String> {
        if let Some(t) = self.token.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(t);
        }
        let given = self.gh_path.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let token = tauri::async_runtime::spawn_blocking(move || gh_token(given.as_deref()))
            .await
            .map_err(|e| Error(e.to_string()))??;
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
        Ok(token)
    }

    fn forget_token(&self) {
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Send a request with auth; on 401 the token is fetched again once
    /// (the user may have re-run `gh auth login`).
    async fn send(&self, make: impl Fn(&reqwest::Client) -> RequestBuilder) -> Result<Response> {
        check(self.send_raw(make).await?).await
    }

    /// `send` without turning error statuses into errors.
    async fn send_raw(&self, make: impl Fn(&reqwest::Client) -> RequestBuilder) -> Result<Response> {
        for attempt in 0..2 {
            let token = self.token().await?;
            let res = make(&self.http)
                .bearer_auth(&token)
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send()
                .await?;
            if res.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.forget_token();
                continue;
            }
            return Ok(res);
        }
        unreachable!()
    }

    async fn rest(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{API}{path}");
        let res = self
            .send(|c| {
                let r = c.request(method.clone(), &url).header("Accept", "application/vnd.github+json");
                match &body {
                    Some(b) => r.json(b),
                    None => r,
                }
            })
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let text = res.text().await?;
        if text.trim().is_empty() { Ok(Value::Null) } else { Ok(serde_json::from_str(&text)?) }
    }

    async fn rest_text(&self, path: &str, accept: &str) -> Result<String> {
        let url = format!("{API}{path}");
        // Logs redirect to signed storage URLs; reqwest drops the Authorization
        // header on cross-host redirects.
        let res = self.send(|c| c.get(&url).header("Accept", accept)).await?;
        Ok(res.text().await?)
    }

    /// A mutation: any GraphQL error fails it (partial data isn't a success).
    pub(crate) async fn mutate(&self, query: &str, variables: Value) -> Result<Value> {
        let body = json!({ "query": query, "variables": variables });
        let res = self.send(|c| c.post(format!("{API}/graphql")).json(&body)).await?;
        let mut v: Value = res.json().await?;
        if let Some(errors) = v.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
            let msg: Vec<&str> = errors.iter().filter_map(|e| e.get("message").and_then(Value::as_str)).collect();
            return Err(Error(format!("GitHub: {}", msg.join("; "))));
        }
        Ok(v["data"].take())
    }

    /// A GraphQL request's whole answer (`data` and `errors`), for callers that
    /// handle partial success themselves (batched mutations).
    pub(crate) async fn graphql_full(&self, query: &str, variables: Value) -> Result<Value> {
        let body = json!({ "query": query, "variables": variables });
        let res = self.send(|c| c.post(format!("{API}/graphql")).json(&body)).await?;
        Ok(res.json().await?)
    }

    pub(crate) async fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let body = json!({ "query": query, "variables": variables });
        let res = self.send(|c| c.post(format!("{API}/graphql")).json(&body)).await?;
        let mut v: Value = res.json().await?;
        if let Some(errors) = v.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
            let msg: Vec<&str> = errors.iter().filter_map(|e| e.get("message").and_then(Value::as_str)).collect();
            if v.get("data").is_none_or(Value::is_null) {
                return Err(Error(format!("GitHub: {}", msg.join("; "))));
            }
        }
        Ok(v["data"].take())
    }
}

/// A non-2xx response as an error with GitHub's message.
async fn check(res: Response) -> Result<Response> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let text = res.text().await.unwrap_or_default();
    let msg = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or(text);
    Err(Error(match status {
        StatusCode::UNAUTHORIZED => "GitHub rejected the token: run `gh auth login` and try again".into(),
        _ => format!("GitHub {}: {}", status.as_u16(), msg.trim()),
    }))
}

fn gh_token(given: Option<&str>) -> Result<String> {
    let gh = shell::which("gh", given)
        .ok_or("The GitHub CLI (gh) wasn't found: install it (https://cli.github.com), or set its path in Settings")?;
    let mut cmd = Command::new(&gh);
    cmd.args(["auth", "token", "--hostname", "github.com"]);
    if let Some(p) = shell::child_path() {
        cmd.env("PATH", p);
    }
    let out = cmd.output()?;
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || token.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Error(format!("Not logged in to GitHub: run `gh auth login` in a terminal. ({})", err.trim())));
    }
    Ok(token)
}

/// Owner and repo names go into URL paths: only GitHub's own name characters.
/// `slug` for other modules.
pub(crate) fn check_slug(owner: &str, repo: &str) -> Result<String> {
    slug(owner, repo)
}

fn slug(owner: &str, repo: &str) -> Result<String> {
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) && s != "." && s != "..";
    if ok(owner) && ok(repo) { Ok(format!("{owner}/{repo}")) } else { Err(Error(format!("Invalid repository: {owner}/{repo}"))) }
}

// ── Commands ────────────────────────────────────────────────────────────────

/// Drop the cached token so the next request asks `gh` again (Refresh calls
/// this, to pick up a new login or newly granted scopes).
#[tauri::command]
pub fn forget_token(gh: State<'_, GitHub>) {
    gh.forget_token();
}

/// Check the login (and remember the `gh` path from Settings); returns the viewer.
#[tauri::command]
pub async fn auth_status(gh: State<'_, GitHub>, gh_path: Option<String>) -> Result<Value> {
    {
        let mut p = gh.gh_path.lock().unwrap_or_else(|e| e.into_inner());
        if *p != gh_path {
            *p = gh_path;
            gh.forget_token();
        }
    }
    let data = gh.graphql("query { viewer { login name avatarUrl } }", json!({})).await?;
    Ok(data["viewer"].clone())
}

const PR_FIELDS: &str = r#"
fragment pr on PullRequest {
  number title url isDraft createdAt updatedAt additions deletions reviewDecision
  author { login avatarUrl }
  repository { nameWithOwner }
  commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
}"#;

/// GitHub search qualifiers limiting results to these owners (users or orgs);
/// repeated `user:` qualifiers are OR'ed. Empty: every owner.
fn owner_filter(owners: &[String]) -> Result<String> {
    let mut out = String::new();
    for o in owners {
        let o = o.trim();
        if o.is_empty() {
            continue;
        }
        if !o.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(Error(format!("Invalid owner name: {o}")));
        }
        out.push_str(" user:");
        out.push_str(o);
    }
    Ok(out)
}

/// Open PRs awaiting the viewer's review, open PRs they reviewed, and their own
/// open PRs, limited to `owners` when given.
#[tauri::command]
pub async fn inbox(gh: State<'_, GitHub>, owners: Vec<String>) -> Result<Value> {
    let f = owner_filter(&owners)?;
    let query = format!(
        r#"query($review: String!, $reviewed: String!, $mine: String!) {{
          review: search(query: $review, type: ISSUE, first: 50) {{ nodes {{ ...pr }} }}
          reviewed: search(query: $reviewed, type: ISSUE, first: 30) {{ nodes {{ ...pr }} }}
          mine: search(query: $mine, type: ISSUE, first: 50) {{ nodes {{ ...pr }} }}
        }}
        {PR_FIELDS}"#
    );
    let base = "is:pr is:open archived:false";
    let vars = json!({
        "review": format!("{base} review-requested:@me{f}"),
        "reviewed": format!("{base} reviewed-by:@me -author:@me{f}"),
        "mine": format!("{base} author:@me{f}"),
    });
    gh.graphql(&query, vars).await
}

/// The viewer and the organizations they belong to: the owners Settings offers.
#[tauri::command]
pub async fn owners(gh: State<'_, GitHub>) -> Result<Vec<String>> {
    let data = gh.graphql("query { viewer { login organizations(first: 100) { nodes { login } } } }", json!({})).await?;
    let mut out: Vec<String> = data["viewer"]["login"].as_str().map(str::to_string).into_iter().collect();
    if let Some(orgs) = data["viewer"]["organizations"]["nodes"].as_array() {
        out.extend(orgs.iter().filter_map(|o| o["login"].as_str().map(str::to_string)));
    }
    Ok(out)
}

/// Repositories the viewer pushed to most recently (the Actions page's picker).
#[tauri::command]
pub async fn recent_repos(gh: State<'_, GitHub>) -> Result<Value> {
    let data = gh
        .graphql(
            "query { viewer { repositories(first: 100, orderBy: {field: PUSHED_AT, direction: DESC}, affiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER]) { nodes { nameWithOwner } } } }",
            json!({}),
        )
        .await?;
    Ok(data["viewer"]["repositories"]["nodes"].clone())
}

#[tauri::command]
pub async fn pr_detail(gh: State<'_, GitHub>, owner: String, repo: String, number: u32) -> Result<Value> {
    slug(&owner, &repo)?;
    let query = r#"query($owner: String!, $repo: String!, $number: Int!) {
      repository(owner: $owner, name: $repo) {
        pullRequest(number: $number) {
          id number title body url state isDraft mergeable createdAt updatedAt
          additions deletions changedFiles baseRefName headRefName baseRefOid headRefOid reviewDecision
          author { login avatarUrl }
          reviewRequests(first: 20) { nodes { requestedReviewer { ... on User { login } ... on Team { name } } } }
          reviews(last: 30) { nodes { author { login avatarUrl } state body submittedAt } }
          # Only the viewer sees their own pending (draft) review.
          pending: reviews(states: PENDING, first: 1) { nodes { id body } }
          reviewThreads(first: 100) { nodes {
            id path line startLine diffSide isOutdated isResolved viewerCanReply viewerCanResolve viewerCanUnresolve
            comments(first: 50) { nodes { id body createdAt state url viewerCanUpdate viewerCanDelete author { login avatarUrl } } }
          } }
          comments(last: 30) { nodes { author { login avatarUrl } body createdAt } }
          files(first: 100) { nodes { path additions deletions changeType } }
          commits(last: 1) { nodes { commit { oid statusCheckRollup { state contexts(first: 50) { nodes {
            __typename
            ... on CheckRun { name conclusion status detailsUrl }
            ... on StatusContext { context state targetUrl }
          } } } } } }
        }
      }
    }"#;
    let mut data = gh.graphql(query, json!({ "owner": owner, "repo": repo, "number": number })).await?;
    let pr = data["repository"]["pullRequest"].take();
    if pr.is_null() {
        return Err(Error(format!("No pull request {owner}/{repo}#{number}")));
    }
    Ok(pr)
}

/// GitHub returns at most 3000 files for a PR (30 pages of 100).
const MAX_FILE_PAGES: u32 = 30;

/// The PR's changed files, each with its patch (GitHub leaves `patch` out for
/// files too large to diff there; `file_diff` computes those). Unlike the
/// whole-PR `.diff`, this has no 20,000-line limit.
#[tauri::command]
pub async fn pr_files(gh: State<'_, GitHub>, owner: String, repo: String, number: u32) -> Result<Vec<Value>> {
    let s = slug(&owner, &repo)?;
    let mut files: Vec<Value> = Vec::new();
    for page in 1..=MAX_FILE_PAGES {
        let v = gh.rest(Method::GET, &format!("/repos/{s}/pulls/{number}/files?per_page=100&page={page}"), None).await?;
        let batch = v.as_array().cloned().unwrap_or_default();
        let last = batch.len() < 100;
        files.extend(batch);
        if last {
            break;
        }
    }
    Ok(files)
}

/// The merge base of `base` and `head` (what PR diffs are against). Compare can
/// 404 at first for a fork's commits, so it is tried twice, then `base` is used.
async fn merge_base(gh: &GitHub, s: &str, base: &str, head: &str) -> String {
    for _ in 0..2 {
        if let Ok(v) = gh.rest(Method::GET, &format!("/repos/{s}/compare/{base}...{head}?per_page=1"), None).await
            && let Some(sha) = v["merge_base_commit"]["sha"].as_str()
        {
            return sha.to_string();
        }
    }
    base.to_string()
}

/// The viewer's "viewed" state of each changed file (GitHub's per-file review
/// checkbox): VIEWED, UNVIEWED, or DISMISSED (viewed, then changed since).
#[tauri::command]
pub async fn viewed_states(gh: State<'_, GitHub>, owner: String, repo: String, number: u32) -> Result<HashMap<String, String>> {
    slug(&owner, &repo)?;
    let query = r#"query($owner: String!, $repo: String!, $number: Int!, $after: String) {
      repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
        files(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { path viewerViewedState } }
      } }
    }"#;
    let mut states = HashMap::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_FILE_PAGES {
        let mut data = gh.graphql(query, json!({ "owner": owner, "repo": repo, "number": number, "after": after })).await?;
        let files = data["repository"]["pullRequest"]["files"].take();
        for f in files["nodes"].as_array().into_iter().flatten() {
            if let (Some(path), Some(state)) = (f["path"].as_str(), f["viewerViewedState"].as_str()) {
                states.insert(path.to_string(), state.to_string());
            }
        }
        match (files["pageInfo"]["hasNextPage"].as_bool(), files["pageInfo"]["endCursor"].as_str()) {
            (Some(true), Some(cursor)) => after = Some(cursor.to_string()),
            _ => break,
        }
    }
    Ok(states)
}

/// Mark a file viewed (reviewed) or not, as GitHub's "Viewed" checkbox does.
#[tauri::command]
pub async fn set_viewed(gh: State<'_, GitHub>, pr_id: String, path: String, viewed: bool) -> Result<()> {
    let m = if viewed { "markFileAsViewed" } else { "unmarkFileAsViewed" };
    gh.mutate(
        &format!("mutation($pr: ID!, $path: String!) {{ {m}(input: {{pullRequestId: $pr, path: $path}}) {{ clientMutationId }} }}"),
        json!({ "pr": pr_id, "path": path }),
    )
    .await?;
    Ok(())
}

/// A file's contents at `rev`, or None where it doesn't exist (added or deleted file).
async fn file_at(gh: &GitHub, s: &str, path: &str, rev: &str) -> Result<Option<Vec<u8>>> {
    let url = format!("{API}/repos/{s}/contents/{}?ref={rev}", urlencode(path));
    let res = gh.send_raw(|c| c.get(&url).header("Accept", "application/vnd.github.raw+json")).await?;
    if res.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(check(res).await?.bytes().await?.to_vec()))
}

fn text(bytes: Option<Vec<u8>>) -> Result<String> {
    let bytes = bytes.unwrap_or_default();
    if bytes.contains(&0) {
        return Err("Binary file".into());
    }
    String::from_utf8(bytes).map_err(|_| "Not a text file (not UTF-8)".into())
}

/// Hunks (`@@ … @@` and the lines after) between two texts, like a GitHub patch.
fn unified(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new).unified_diff().context_radius(3).to_string()
}

/// The patch of one file GitHub didn't diff (too large): both versions are
/// fetched and diffed here.
#[tauri::command]
pub async fn file_diff(
    gh: State<'_, GitHub>,
    owner: String,
    repo: String,
    path: String,
    old_path: Option<String>,
    base: String,
    head: String,
) -> Result<String> {
    let s = slug(&owner, &repo)?;
    sha(&base)?;
    sha(&head)?;
    let old_path = old_path.unwrap_or_else(|| path.clone());
    let base = merge_base(&gh, &s, &base, &head).await;
    let (old, new) = tokio::join!(file_at(&gh, &s, &old_path, &base), file_at(&gh, &s, &path, &head));
    let (old, new) = (text(old?)?, text(new?)?);
    tauri::async_runtime::spawn_blocking(move || unified(&old, &new)).await.map_err(|e| Error(e.to_string()))
}

/// A text file's contents at commit `rev` (for Claude's file review).
#[tauri::command]
pub async fn file_content(gh: State<'_, GitHub>, owner: String, repo: String, path: String, rev: String) -> Result<String> {
    let s = slug(&owner, &repo)?;
    sha(&rev)?;
    match file_at(&gh, &s, &path, &rev).await? {
        Some(bytes) => text(Some(bytes)),
        None => Err(Error(format!("{path} doesn't exist at {}", &rev[..7.min(rev.len())]))),
    }
}

/// Commit ids go into URL paths: hex only.
fn sha(s: &str) -> Result<()> {
    if (7..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit()) { Ok(()) } else { Err(Error(format!("Invalid commit id: {s}"))) }
}

// ── Reviews: GitHub's pending (draft) reviews ───────────────────────────────
// Comments go into the viewer's pending review as they are written (saved on
// GitHub, visible only to them, also on github.com) and are published when the
// review is submitted. Ids are GraphQL node ids from `pr_detail`.

const DIFF_SIDES: [&str; 2] = ["LEFT", "RIGHT"];
const EVENTS: [&str; 3] = ["APPROVE", "REQUEST_CHANGES", "COMMENT"];

/// The viewer's pending review: `review_id` if there is one, else a new one on `commit`.
async fn pending_review(gh: &GitHub, pr_id: &str, review_id: Option<String>, commit: &str) -> Result<String> {
    if let Some(id) = review_id.filter(|id| !id.is_empty()) {
        return Ok(id);
    }
    sha(commit)?;
    let v = gh
        .mutate(
            "mutation($pr: ID!, $commit: GitObjectID) { addPullRequestReview(input: {pullRequestId: $pr, commitOID: $commit}) { pullRequestReview { id } } }",
            json!({ "pr": pr_id, "commit": commit }),
        )
        .await?;
    v["addPullRequestReview"]["pullRequestReview"]["id"].as_str().map(str::to_string).ok_or_else(|| "GitHub didn't create a draft review".into())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewComment {
    pr_id: String,
    review_id: Option<String>,
    commit: String,
    path: String,
    line: u32,
    /// "LEFT" (old file) or "RIGHT" (new file).
    side: String,
    body: String,
}

/// Start a comment thread on a diff line, in the pending review (created if
/// needed). Returns the pending review's id.
#[tauri::command]
pub async fn review_comment(gh: State<'_, GitHub>, comment: NewComment) -> Result<String> {
    if !DIFF_SIDES.contains(&comment.side.as_str()) {
        return Err(Error(format!("Unknown diff side {}", comment.side)));
    }
    let review = pending_review(&gh, &comment.pr_id, comment.review_id, &comment.commit).await?;
    gh.mutate(
        "mutation($review: ID!, $path: String!, $line: Int!, $side: DiffSide!, $body: String!) {
          addPullRequestReviewThread(input: {pullRequestReviewId: $review, path: $path, line: $line, side: $side, body: $body}) { thread { id } }
        }",
        json!({ "review": review, "path": comment.path, "line": comment.line, "side": comment.side, "body": comment.body }),
    )
    .await?;
    Ok(review)
}

/// Reply to a thread, in the pending review (created if needed). Returns its id.
#[tauri::command]
pub async fn review_reply(gh: State<'_, GitHub>, pr_id: String, review_id: Option<String>, commit: String, thread_id: String, body: String) -> Result<String> {
    let review = pending_review(&gh, &pr_id, review_id, &commit).await?;
    gh.mutate(
        "mutation($review: ID!, $thread: ID!, $body: String!) {
          addPullRequestReviewThreadReply(input: {pullRequestReviewId: $review, pullRequestReviewThreadId: $thread, body: $body}) { comment { id } }
        }",
        json!({ "review": review, "thread": thread_id, "body": body }),
    )
    .await?;
    Ok(review)
}

#[tauri::command]
pub async fn review_edit_comment(gh: State<'_, GitHub>, comment_id: String, body: String) -> Result<()> {
    gh.mutate(
        "mutation($id: ID!, $body: String!) { updatePullRequestReviewComment(input: {pullRequestReviewCommentId: $id, body: $body}) { pullRequestReviewComment { id } } }",
        json!({ "id": comment_id, "body": body }),
    )
    .await?;
    Ok(())
}

#[tauri::command]
pub async fn review_delete_comment(gh: State<'_, GitHub>, comment_id: String) -> Result<()> {
    gh.mutate("mutation($id: ID!) { deletePullRequestReviewComment(input: {id: $id}) { clientMutationId } }", json!({ "id": comment_id })).await?;
    Ok(())
}

/// Save the pending review's summary (so it survives like the comments do).
#[tauri::command]
pub async fn review_save_body(gh: State<'_, GitHub>, review_id: String, body: String) -> Result<()> {
    gh.mutate(
        "mutation($id: ID!, $body: String!) { updatePullRequestReview(input: {pullRequestReviewId: $id, body: $body}) { pullRequestReview { id } } }",
        json!({ "id": review_id, "body": body }),
    )
    .await?;
    Ok(())
}

/// Publish the review: the pending one if there is one (with its comments),
/// else a new review with just the summary.
#[tauri::command]
pub async fn review_submit(gh: State<'_, GitHub>, pr_id: String, review_id: Option<String>, commit: String, event: String, body: String) -> Result<()> {
    if !EVENTS.contains(&event.as_str()) {
        return Err(Error(format!("Unknown review event {event}")));
    }
    match review_id.filter(|id| !id.is_empty()) {
        Some(id) => {
            gh.mutate(
                "mutation($id: ID!, $event: PullRequestReviewEvent!, $body: String) {
                  submitPullRequestReview(input: {pullRequestReviewId: $id, event: $event, body: $body}) { pullRequestReview { id } }
                }",
                json!({ "id": id, "event": event, "body": body }),
            )
            .await?;
        }
        None => {
            sha(&commit)?;
            gh.mutate(
                "mutation($pr: ID!, $commit: GitObjectID, $event: PullRequestReviewEvent!, $body: String) {
                  addPullRequestReview(input: {pullRequestId: $pr, commitOID: $commit, event: $event, body: $body}) { pullRequestReview { id } }
                }",
                json!({ "pr": pr_id, "commit": commit, "event": event, "body": body }),
            )
            .await?;
        }
    }
    Ok(())
}

/// Throw the pending review away, with all its comments.
#[tauri::command]
pub async fn review_discard(gh: State<'_, GitHub>, review_id: String) -> Result<()> {
    gh.mutate("mutation($id: ID!) { deletePullRequestReview(input: {pullRequestReviewId: $id}) { clientMutationId } }", json!({ "id": review_id })).await?;
    Ok(())
}

#[tauri::command]
pub async fn thread_resolve(gh: State<'_, GitHub>, thread_id: String, resolved: bool) -> Result<()> {
    let m = if resolved { "resolveReviewThread" } else { "unresolveReviewThread" };
    gh.mutate(&format!("mutation($id: ID!) {{ {m}(input: {{threadId: $id}}) {{ thread {{ id }} }} }}"), json!({ "id": thread_id })).await?;
    Ok(())
}

/// Recent workflow runs, optionally for one branch.
#[tauri::command]
pub async fn runs(gh: State<'_, GitHub>, owner: String, repo: String, branch: Option<String>) -> Result<Value> {
    let s = slug(&owner, &repo)?;
    let mut path = format!("/repos/{s}/actions/runs?per_page=40");
    if let Some(b) = branch.filter(|b| !b.is_empty()) {
        path.push_str("&branch=");
        path.push_str(&urlencode(&b));
    }
    let mut v = gh.rest(Method::GET, &path, None).await?;
    Ok(v["workflow_runs"].take())
}

#[tauri::command]
pub async fn run_jobs(gh: State<'_, GitHub>, owner: String, repo: String, run_id: u64) -> Result<Value> {
    let s = slug(&owner, &repo)?;
    let mut v = gh.rest(Method::GET, &format!("/repos/{s}/actions/runs/{run_id}/jobs?per_page=100"), None).await?;
    Ok(v["jobs"].take())
}

#[tauri::command]
pub async fn job_log(gh: State<'_, GitHub>, owner: String, repo: String, job_id: u64) -> Result<String> {
    let s = slug(&owner, &repo)?;
    gh.rest_text(&format!("/repos/{s}/actions/jobs/{job_id}/logs"), "application/vnd.github+json").await
}

/// `action`: "rerun", "rerun-failed" or "cancel".
#[tauri::command]
pub async fn run_action(gh: State<'_, GitHub>, owner: String, repo: String, run_id: u64, action: String) -> Result<()> {
    let s = slug(&owner, &repo)?;
    let tail = match action.as_str() {
        "rerun" => "rerun",
        "rerun-failed" => "rerun-failed-jobs",
        "cancel" => "cancel",
        _ => return Err(Error(format!("Unknown run action {action}"))),
    };
    gh.rest(Method::POST, &format!("/repos/{s}/actions/runs/{run_id}/{tail}"), None).await?;
    Ok(())
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_rejects_path_tricks() {
        assert!(slug("arshadm", "ghbuddy").is_ok());
        assert!(slug("a.b-c_d", "x.y").is_ok());
        assert!(slug("..", "x").is_err());
        assert!(slug("a/b", "x").is_err());
        assert!(slug("a", "x?y").is_err());
        assert!(slug("", "x").is_err());
    }

    #[test]
    fn owner_filter_builds_qualifiers() {
        let o = |v: &[&str]| owner_filter(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(o(&[]).unwrap(), "");
        assert_eq!(o(&["arshadm", " teenygrad ", ""]).unwrap(), " user:arshadm user:teenygrad");
        assert!(o(&["a b"]).is_err());
        assert!(o(&["x\" is:closed"]).is_err());
    }

    #[test]
    fn unified_matches_patch_format() {
        let d = unified("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(d, "@@ -1,3 +1,4 @@\n a\n-b\n+B\n c\n+d\n");
        assert_eq!(unified("", "x\n"), "@@ -0,0 +1 @@\n+x\n");
    }

    #[test]
    fn sha_is_hex() {
        assert!(sha("6bacd2c").is_ok());
        assert!(sha("main").is_err());
        assert!(sha("abc/../x").is_err());
    }

    #[test]
    fn urlencode_branch() {
        assert_eq!(urlencode("feat/x y&z"), "feat/x%20y%26z");
    }
}
