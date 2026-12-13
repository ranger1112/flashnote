import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ui } from "./dom";
import { refreshSettings, settings } from "./settings-store";
import { toast } from "./toast";

/**
 * 云同步 UI：设置面板里的配置表单、历史面板底部的状态与冲突提示。
 *
 * 状态由后端驱动：每轮同步结束会广播 `sync-status`，这里只负责把它翻译成
 * 一行中文；表单保存成功后才真正落盘，失败时保留用户输入。
 */

export interface SyncSummary {
  uploaded: number;
  downloaded: number;
  merged: number;
  deleted: number;
  skipped: number;
  conflicts: number;
  aborted: boolean;
  incomplete: boolean;
  errors: string[];
  warnings: string[];
  startedAt: string;
  finishedAt: string | null;
}

export interface SyncStatus {
  configured: boolean;
  enabled: boolean;
  running: boolean;
  lastSyncAt: string | null;
  lastError: string | null;
  degraded: string | null;
  summary: SyncSummary | null;
  conflicts: number;
}

interface SyncTestResult {
  files: number;
  degraded: string | null;
  message: string;
}

interface PasswordSaveResult {
  persistent: boolean;
  warning: string | null;
}

function formatTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" });
}

let pendingSince: number | null = null;
let lastStatus: SyncStatus | null = null;
/// 状态刷新是异步的：慢响应回来时如果已经有更新的状态，直接丢弃。
let statusSeq = 0;
let savingConfig = false;

type SyncKindValue = "webdav" | "github";
interface SyncFormDraft {
  url: string;
  username: string;
}

/** 当前表单对应的同步方式；切换方式时用它保存/恢复各自的表单草稿。 */
let formKind: SyncKindValue = "webdav";
const formDrafts = new Map<SyncKindValue, SyncFormDraft>();

type StatusListener = (status: SyncStatus) => void;
const statusListeners: StatusListener[] = [];

/** 订阅同步状态变化（历史面板据此刷新日期级的文件状态）。 */
export function subscribeSyncStatus(listener: StatusListener): void {
  statusListeners.push(listener);
}

/** 本地写入成功后调用：下一轮同步开始前显示「待同步」。 */
export function markSyncPending(): void {
  if (!settings.sync.enabled) return;
  pendingSince = Date.now();
  if (lastStatus) paintSyncIndicator(lastStatus);
}

function paintSyncIndicator(status: SyncStatus): void {
  const el = ui.syncIndicator;
  el.className = "sync-indicator";
  el.removeAttribute("title");
  if (!status.configured || !status.enabled) {
    el.textContent = "";
    pendingSince = null;
    return;
  }
  if (status.running) {
    el.textContent = "同步中";
    el.classList.add("running");
    return;
  }
  if (status.lastError) {
    el.textContent = "同步失败";
    el.classList.add("error");
    el.title = status.lastError;
    return;
  }
  if (status.summary?.incomplete) {
    el.textContent = "部分同步";
    el.classList.add("pending");
    el.title = status.summary.warnings.join("；");
    return;
  }
  if (pendingSince !== null) {
    const started = status.summary?.startedAt ? Date.parse(status.summary.startedAt) : NaN;
    if (!Number.isNaN(started) && started >= pendingSince) {
      pendingSince = null;
    }
  }
  if (pendingSince !== null) {
    el.textContent = "待同步";
    el.classList.add("pending");
    return;
  }
  if (status.lastSyncAt) {
    el.textContent = "已同步";
    el.classList.add("synced");
    const warnings = status.summary?.warnings ?? [];
    el.title =
      warnings.length > 0
        ? `上次同步 ${formatTime(status.lastSyncAt)}；${warnings.join("；")}`
        : `上次同步 ${formatTime(status.lastSyncAt)}`;
  } else {
    el.textContent = "等待同步";
  }
}

/** 上一轮明细/警告是否应该显示：未配置、关闭、同步中或有错误时都不显示。 */
function summaryVisible(status: SyncStatus): boolean {
  return Boolean(
    status.summary && status.configured && status.enabled && !status.running && !status.lastError,
  );
}

/** 一句话状态：设置区显示完整版，历史面板只显示第一段。 */
export function describeStatus(status: SyncStatus): string[] {
  const parts: string[] = [];
  if (!status.configured) {
    parts.push("未配置");
  } else if (!status.enabled) {
    parts.push("已关闭");
  } else if (status.running) {
    parts.push("正在同步…");
  } else if (status.lastError) {
    parts.push(`同步失败：${status.lastError}`);
  } else if (status.summary?.incomplete) {
    parts.push("部分同步");
  } else if (status.lastSyncAt) {
    parts.push(`上次同步 ${formatTime(status.lastSyncAt)}`);
  } else {
    parts.push("等待首次同步");
  }

  if (status.degraded) parts.push(status.degraded);

  // 只有启用中的配置才展示上一轮明细，否则「未配置」旁边挂一串数字很误导
  const summary = status.summary;
  if (summary && summaryVisible(status)) {
    const changed =
      summary.uploaded + summary.downloaded + summary.merged + summary.deleted;
    if (changed > 0) {
      parts.push(
        `上传 ${summary.uploaded} · 下载 ${summary.downloaded} · 合并 ${summary.merged} · 删除 ${summary.deleted}`,
      );
    }
    // 警告（超过 2 MiB、文件读不了等）以前只留在后端日志里，界面照样显示
    // 「已同步」；这里至少把第一条摆到状态行上。
    if (summary.warnings.length > 0) {
      const rest =
        summary.warnings.length > 1 ? `（共 ${summary.warnings.length} 条）` : "";
      parts.push(`${summary.warnings[0]}${rest}`);
    }
  }
  return parts;
}

export function paintSyncStatus(status: SyncStatus): void {
  const previous = lastStatus;
  lastStatus = status;
  // 有任何更新来源（保存、广播、手动刷新）都作废在途的旧响应。
  statusSeq += 1;
  paintSyncIndicator(status);
  // 只有「又成功同步了一轮」才清掉红色错误行：单纯刷新状态不能抹掉
  // 「地址已变更，请重新填写密码」这类还需要用户处理的提示。
  if (!status.lastError && status.lastSyncAt !== previous?.lastSyncAt) {
    ui.syncError.textContent = "";
  }

  const hasWarnings = Boolean(status.summary?.warnings.length && summaryVisible(status));
  ui.syncStatusText.textContent = describeStatus(status).join(" · ");
  ui.syncStatusText.classList.toggle("warn", Boolean(status.degraded) || hasWarnings);
  ui.syncStatusText.classList.toggle("bad", Boolean(status.lastError));

  ui.syncFootStatus.textContent =
    status.configured && status.enabled ? describeStatus(status)[0] : "云同步未启用";
  ui.syncConflicts.hidden = status.conflicts === 0;
  ui.syncConflicts.textContent = `${status.conflicts} 个冲突副本`;

  for (const listener of statusListeners) listener(status);
}

/** 两种后端的字段含义不同，标签和占位符跟着切换。 */
function paintSyncKind(): void {
  const github = ui.syncKind.value === "github";
  ui.syncUrlLabel.textContent = github ? "仓库地址" : "WebDAV 地址";
  ui.syncUrl.placeholder = github
    ? "https://github.com/owner/repo"
    : "https://dav.example.com/dav/";
  ui.syncUsernameLabel.textContent = github ? "分支（可选）" : "用户名";
  ui.syncUsername.placeholder = github ? "留空使用仓库默认分支" : "";
  ui.syncPasswordLabel.textContent = github ? "Personal Access Token" : "密码 / 应用密码";
  ui.syncPassword.placeholder = github
    ? "Fine-grained token（Contents: Read and write）；留空则保留已保存的令牌"
    : "留空则保留已保存的密码（改地址或用户名后需重新输入）";
  // http 只对 WebDAV 有意义
  ui.syncAllowHttp.closest("label")?.toggleAttribute("hidden", github);
}

/** 用已保存的设置回填表单；密码框始终留空，避免把密码画到界面上。 */
export function paintSyncForm(): void {
  const sync = settings.sync;
  formKind = sync.kind;
  formDrafts.clear();
  ui.syncEnabled.checked = sync.enabled;
  ui.syncKind.value = sync.kind;
  ui.syncUrl.value = sync.url;
  ui.syncUsername.value = sync.username;
  ui.syncPassword.value = "";
  ui.syncInterval.value = String(sync.intervalMinutes);
  ui.syncAllowHttp.checked = sync.allowInsecureHttp;
  ui.syncDevice.value = sync.deviceName;
  ui.syncError.textContent = "";
  paintSyncKind();
}

function readSyncForm() {
  return {
    kind: ui.syncKind.value === "github" ? "github" : "webdav",
    enabled: ui.syncEnabled.checked,
    url: ui.syncUrl.value.trim(),
    username: ui.syncUsername.value.trim(),
    intervalMinutes: Number(ui.syncInterval.value),
    allowInsecureHttp: ui.syncAllowHttp.checked,
    deviceName: ui.syncDevice.value.trim(),
  };
}

/** 只差末尾斜杠的地址是同一个远端。 */
/** 与后端 `remote_identity` 同口径：域名大小写、query、尾斜杠都不算换远端。 */
function normalizeSyncUrl(value: string): string {
  const trimmed = value.trim();
  try {
    const url = new URL(trimmed);
    url.search = "";
    url.hash = "";
    return url.toString().replace(/\/+$/, "");
  } catch {
    return trimmed.replace(/\/+$/, "");
  }
}

/** GitHub 仓库地址的规范形：只保留 owner/repo，大小写不敏感。 */
function normalizeRepoUrl(value: string): string {
  const match = /github\.com[/:]+([^/\s]+)\/([^/\s#?]+)/i.exec(value.trim());
  if (!match) return value.trim();
  return `${match[1].toLowerCase()}/${match[2].replace(/\.git$/i, "").toLowerCase()}`;
}

/** 与后端 parse_repo 一致，目录页仅取 tree 后第一段，分支名区分大小写。 */
function githubBranch({ url, username }: SyncFormDraft): string {
  const parts = url.trim().split(/[?#]/, 1)[0].replace(/^https?:\/\//, "").split("/").filter(Boolean);
  return parts[3] === "tree" && parts[4] ? parts[4] : username.trim();
}

/** 公网明文 http 需要用户再确认一次；本机与私网地址不打扰。 */
function needsInsecureConfirmation(url: string): boolean {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:") {
      return false;
    }
    const host = parsed.hostname;
    const isLoopback = host === "localhost" || host === "127.0.0.1" || host === "[::1]";
    const isPrivate =
      /^10\./.test(host) ||
      /^192\.168\./.test(host) ||
      /^172\.(1[6-9]|2\d|3[01])\./.test(host);
    return !isLoopback && !isPrivate;
  } catch {
    return false;
  }
}

async function saveSyncConfig(): Promise<void> {
  if (savingConfig) {
    return;
  }
  ui.syncError.textContent = "";
  const form = readSyncForm();
  // 与后端 credential_identity 同口径：GitHub 只看仓库（分支不参与），
  // WebDAV 才把账号算进去。
  const identityChanged =
    settings.sync.kind !== form.kind ||
    (form.kind === "github"
      ? normalizeRepoUrl(settings.sync.url) !== normalizeRepoUrl(form.url)
      : normalizeSyncUrl(settings.sync.url) !== normalizeSyncUrl(form.url) ||
        settings.sync.username.trim() !== form.username);
  if (form.kind === "webdav" && form.allowInsecureHttp && needsInsecureConfirmation(form.url)) {
    if (typeof window.confirm !== "function") {
      // 拿不到确认对话框时宁可拒绝保存，也不能静默把密码发到公网明文地址。
      ui.syncError.textContent = "无法显示确认对话框，已取消保存";
      return;
    }
    if (!window.confirm("这个地址不是本机或内网，笔记与密码会以明文传输。仍要保存吗？")) {
      return;
    }
  }

  savingConfig = true;
  ui.syncSave.disabled = true;
  try {
    const status = await invoke<SyncStatus>("update_sync_config", {
      config: form,
    });
    // 配置先落盘，再单独保存密码：凭据管理器失败不该回滚服务器地址。
    const password = ui.syncPassword.value;
    let passwordFailed = false;
    if (password) {
      try {
        const saved = await invoke<PasswordSaveResult>("save_sync_password", { password });
        ui.syncPassword.value = "";
        if (saved.warning) toast(saved.warning, true, 6000);
        // 凭据管理器不可用时后端仍返回成功（密码只在本次会话内存里），
        // 这里必须按失败提示，否则用户以为重启后还能同步。
        if (!saved.persistent) {
          passwordFailed = true;
        }
      } catch (error) {
        passwordFailed = true;
        toast(String(error), true);
      }
    }
    await refreshSettings();
    paintSyncStatus(status);
    if (passwordFailed) {
      // 绝不能用「已保存」盖掉刚刚的密码错误：用户会以为下次启动还能同步。
      const message = "配置已保存，但密码未能保存；请重试或检查系统凭据管理器";
      ui.syncError.textContent = message;
      toast(message, true, 6000);
    } else {
      toast("云同步设置已保存");
    }
    if (identityChanged && !password) {
      // 后端已清掉旧凭据，这里必须明确告诉用户，否则下一轮只会看到“同步失败”。
      const message = "地址或用户名已变更，请重新填写密码";
      ui.syncError.textContent = message;
      toast(message, true, 6000);
    }
  } catch (error) {
    ui.syncError.textContent = String(error);
    toast(String(error), true);
  } finally {
    savingConfig = false;
    ui.syncSave.disabled = false;
  }
}

async function testConnection(): Promise<void> {
  ui.syncError.textContent = "";
  ui.syncTest.disabled = true;
  try {
    const password = ui.syncPassword.value || null;
    const result = await invoke<SyncTestResult>("test_sync_connection", {
      config: readSyncForm(),
      password,
    });
    ui.syncStatusText.textContent = result.message;
    ui.syncStatusText.classList.remove("bad");
    ui.syncStatusText.classList.toggle("warn", Boolean(result.degraded));
    toast(result.message);
  } catch (error) {
    ui.syncError.textContent = String(error);
    toast(String(error), true);
    // 失败时状态行可能还停在「已连接」，直接改成失败，避免三处信息互相矛盾。
    ui.syncStatusText.textContent = "测试连接失败";
    ui.syncStatusText.classList.remove("warn");
    ui.syncStatusText.classList.add("bad");
  } finally {
    ui.syncTest.disabled = false;
  }
}

/** 表单与已保存配置是否有差异（地址按同步方式的规范化口径比较）。 */
function formDiffersFromSaved(): boolean {
  // 密码框里有内容说明用户刚输入但还没保存，同样算未保存的改动
  if (ui.syncPassword.value) return true;
  const form = readSyncForm();
  const saved = settings.sync;
  if (form.kind !== saved.kind) return true;
  const sameTarget =
    form.kind === "github"
      ? normalizeRepoUrl(form.url) === normalizeRepoUrl(saved.url) && githubBranch(form) === githubBranch(saved)
      : normalizeSyncUrl(form.url) === normalizeSyncUrl(saved.url) && form.username === saved.username.trim();
  return (
    !sameTarget ||
    form.enabled !== saved.enabled ||
    form.intervalMinutes !== saved.intervalMinutes ||
    form.allowInsecureHttp !== saved.allowInsecureHttp ||
    form.deviceName !== saved.deviceName
  );
}

async function syncNow(): Promise<void> {
  // 「立即同步」读的是已保存配置：表单里刚勾上启用但还没保存时，直接同步
  // 只会收到「云同步已关闭」，和界面上的勾选状态互相矛盾。
  if (formDiffersFromSaved()) {
    const message = "有未保存的同步设置，请先点「保存」后再同步";
    ui.syncError.textContent = message;
    toast(message, true, 3000);
    return;
  }
  try {
    ui.syncError.textContent = "";
    await invoke("sync_now");
    toast("已开始同步");
  } catch (error) {
    toast(String(error), true);
  }
}

export async function refreshSyncStatus(): Promise<void> {
  const seq = ++statusSeq;
  try {
    const status = await invoke<SyncStatus>("get_sync_status");
    if (seq !== statusSeq) {
      return; // 期间已经有更新的状态，丢弃这份旧快照
    }
    paintSyncStatus(status);
  } catch (error) {
    // 状态读不到不影响主流程，下一次广播会补上
    console.error("读取同步状态失败", error);
  }
}

/** 模块加载时绑定同步相关控件与事件（由 main.ts 调用一次）。 */
export function initSync(): void {
  ui.syncKind.addEventListener("change", () => {
    const next: SyncKindValue = ui.syncKind.value === "github" ? "github" : "webdav";
    if (next === formKind) return;
    // 两种方式下地址与这一栏的含义不同（账号 vs 分支），按方式分别保留表单草稿；
    // 切回已保存的方式时优先恢复已保存的值，避免 GitHub 分支被静默清空。
    formDrafts.set(formKind, { url: ui.syncUrl.value, username: ui.syncUsername.value });
    formKind = next;
    const saved =
      next === settings.sync.kind
        ? { url: settings.sync.url, username: settings.sync.username }
        : null;
    const draft = formDrafts.get(next) ?? saved ?? { url: "", username: "" };
    ui.syncUrl.value = draft.url;
    ui.syncUsername.value = draft.username;
    // 密码栏始终清空：WebDAV 的应用密码不能被当成 GitHub 的令牌存下去
    ui.syncPassword.value = "";
    paintSyncKind();
  });
  ui.syncSave.addEventListener("click", () => void saveSyncConfig());
  ui.syncTest.addEventListener("click", () => void testConnection());
  ui.syncNow.addEventListener("click", () => void syncNow());
  ui.syncConflicts.addEventListener("click", () => {
    void invoke("open_notes_dir").catch((error) => toast(String(error), true));
  });

  void listen<SyncStatus>("sync-status", (event) => paintSyncStatus(event.payload)).catch(
    (error) => console.error("监听同步状态失败", error),
  );
}
