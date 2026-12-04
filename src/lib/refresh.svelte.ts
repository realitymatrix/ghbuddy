// ⌘R / Ctrl+R (and the toolbar button): pages reload their data when `tick` changes.
import { invoke } from '@tauri-apps/api/core';

export const refresh = $state({ tick: 0 });

/** Forget the cached `gh` token first, so a new login or new scopes are picked up. */
export async function requestRefresh() {
	try {
		await invoke('forget_token');
	} catch {
		// Not fatal: pages reload with the old token.
	}
	refresh.tick++;
}
