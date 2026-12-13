import { invoke } from "@tauri-apps/api/core";
import { activeContinuation, restoreContinuation, syncContinuationDraft } from "./continuation";
import { getText, setText } from "./editor";
import { toast } from "./toast";

export const DRAFT_KEY = "flashnote.draft";

let draftTimer: number | undefined;
let draftWrites = Promise.resolve();

/** 写入与清除按调用顺序执行，避免迟到的旧草稿覆盖新内容。 */
function queueWrite(write: () => Promise<void>): Promise<void> {
  const result = draftWrites.then(write);
  draftWrites = result.catch(() => {});
  return result;
}

export function scheduleDraftSave(): void {
  if (draftTimer !== undefined) window.clearTimeout(draftTimer);
  draftTimer = window.setTimeout(() => {
    draftTimer = undefined;
    void persistDraft().catch(() => {}); // 后台失败时下一次输入会重试
  }, 500);
}

async function persistDraft(): Promise<void> {
  const content = getText();
  const target = activeContinuation();
  await queueWrite(() => invoke<void>("save_draft", { content }));
  if (target === activeContinuation()) syncContinuationDraft(content);
}

export async function flushDraft(): Promise<boolean> {
  if (draftTimer !== undefined) {
    window.clearTimeout(draftTimer);
    draftTimer = undefined;
  }
  try {
    await persistDraft();
    return true;
  } catch (error) {
    toast(`草稿保存失败，请重试。${String(error)}`, true);
    return false;
  }
}

/** 保存成功后清掉排队的草稿、本地旧副本与服务端草稿。 */
export function clearStoredDraft(): void {
  if (draftTimer !== undefined) {
    window.clearTimeout(draftTimer);
    draftTimer = undefined;
  }
  localStorage.removeItem(DRAFT_KEY);
  void queueWrite(() => invoke<void>("clear_draft"));
}

/** 启动时读取磁盘草稿；首次升级时把 localStorage 中的旧草稿迁移过来。 */
export async function restoreDraft(): Promise<void> {
  const legacyDraft = localStorage.getItem(DRAFT_KEY);
  const draft = await invoke<string>("load_draft");
  // 读取期间用户可能已经开始输入，不要用磁盘内容把它盖掉
  if (getText() === "") {
    if (draft) {
      setText(draft, { caret: "end" });
      restoreContinuation(draft);
    } else if (legacyDraft) {
      setText(legacyDraft, { caret: "end" });
      restoreContinuation(legacyDraft);
    }
  }

  if (legacyDraft !== null) {
    if (draft) {
      // 磁盘上已有更新的草稿，旧副本可以丢弃
      localStorage.removeItem(DRAFT_KEY);
    } else {
      // 迁移成功才删 localStorage；失败时保留，下次启动还能重试
      try {
        await queueWrite(() => invoke<void>("save_draft", { content: legacyDraft }));
        localStorage.removeItem(DRAFT_KEY);
      } catch {
        // 保留 localStorage 里的旧草稿
      }
    }
  }
}
