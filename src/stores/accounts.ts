import { create } from "zustand";
import * as api from "@/lib/api";
import { ENCRYPTED_CREDENTIAL_REASON } from "@/lib/api";
import { isWorkbuddyCurrent } from "@/lib/account-current";
import type { AccountMeta, AppStatus, CreditExpiry, Region } from "@/lib/types";

/** 单个 region 的账号/状态/积分切片。CN 的切片与既有顶层字段同形，便于兼容既有调用方。 */
export interface RegionSlice {
  accounts: AccountMeta[];
  status: AppStatus | null;
  loading: boolean;
  error: string | null;
  creditMap: Record<string, CreditExpiry>;
  creditLoadingMap: Record<string, boolean>;
  refreshingCredits: boolean;
}

function emptySlice(): RegionSlice {
  return {
    accounts: [],
    status: null,
    loading: false,
    error: null,
    creditMap: {},
    creditLoadingMap: {},
    refreshingCredits: false,
  };
}

/** In-flight credit fetches per region: id → 在飞 Promise（并发去重 + 可等待）。 */
const creditInflight: Record<Region, Map<string, Promise<void>>> = { cn: new Map(), global: new Map() };

/** 多账号批量取积分的起步错峰：每个账号间隔 1200ms（上限 4.5s），避免同秒把多号打向同一出口 IP。 */
const CREDIT_STAGGER_STEP_MS = 1200;
const CREDIT_STAGGER_MAX_MS = 4500;

/** 批次内第 index 个账号的起步延时（导出供单测钉住错峰语义）。 */
export function creditStaggerDelayMs(index: number): number {
  if (!Number.isFinite(index) || index <= 0) return 0;
  return Math.min(index * CREDIT_STAGGER_STEP_MS, CREDIT_STAGGER_MAX_MS);
}

function sleepMs(ms: number): Promise<void> {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}
const statusInflight: Partial<Record<Region, Promise<AppStatus>>> = {};

const AUTO_IMPORT_SUPPRESSED_PREFIX = "buddy-switch.auto-import-suppressed.";

function readSuppressedUids(region: Region): Set<string> {
  try {
    const raw = window.localStorage.getItem(`${AUTO_IMPORT_SUPPRESSED_PREFIX}${region}`);
    if (!raw) return new Set();
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return new Set();
    return new Set(parsed.filter((item): item is string => typeof item === "string" && item.length > 0));
  } catch {
    return new Set();
  }
}

function writeSuppressedUids(region: Region, uids: Set<string>): void {
  try {
    const key = `${AUTO_IMPORT_SUPPRESSED_PREFIX}${region}`;
    if (uids.size === 0) {
      window.localStorage.removeItem(key);
    } else {
      window.localStorage.setItem(key, JSON.stringify([...uids]));
    }
  } catch {
    // 隐私模式或存储不可用时静默降级
  }
}

export function isAutoImportSuppressed(region: Region, uid: string): boolean {
  return readSuppressedUids(region).has(uid);
}

export function suppressAutoImport(region: Region, uid: string): void {
  if (!uid) return;
  const uids = readSuppressedUids(region);
  uids.add(uid);
  writeSuppressedUids(region, uids);
}

export function unsuppressAutoImport(region: Region, uid: string): void {
  if (!uid) return;
  const uids = readSuppressedUids(region);
  if (uids.delete(uid)) {
    writeSuppressedUids(region, uids);
  }
}

function fetchStatus(region: Region): Promise<AppStatus> {
  const existing = statusInflight[region];
  if (existing) return existing;
  const promise = api.getStatus(region).finally(() => {
    statusInflight[region] = undefined;
  });
  statusInflight[region] = promise;
  return promise;
}

async function fetchCreditExpiry(id: string, region: Region): Promise<CreditExpiry> {
  try {
    return await api.getCreditExpiry(id, region);
  } catch (e) {
    return { ok: false, error: api.asError(e) };
  }
}

/** 从整体 state 取出某 region 的切片；CN 复用顶层字段，Global 读 `global`。 */
export function selectRegionSlice(state: AccountsState, region: Region): RegionSlice {
  if (region === "global") return state.global;
  return {
    accounts: state.accounts,
    status: state.status,
    loading: state.loading,
    error: state.error,
    creditMap: state.creditMap,
    creditLoadingMap: state.creditLoadingMap,
    refreshingCredits: state.refreshingCredits,
  };
}

/** 生成 zustand set 所需的局部状态：CN 直接写入顶层，Global 合并到 `global`。 */
function regionPatch(
  state: AccountsState,
  region: Region,
  patch: Partial<RegionSlice>,
): Partial<AccountsState> {
  if (region === "cn") return patch as Partial<AccountsState>;
  return { global: { ...state.global, ...patch } };
}

interface AccountsState {
  // —— CN（保持既有语义，兼容 App/Settings/统计页/钩子等既有调用方） ——
  accounts: AccountMeta[];
  status: AppStatus | null;
  loading: boolean;
  error: string | null;
  creditMap: Record<string, CreditExpiry>;
  creditLoadingMap: Record<string, boolean>;
  refreshingCredits: boolean;
  /**
   * 各 region「上一次积分取数完成」的墙钟（`0` = 本次会话还没取过）。
   *
   * ★ 必须**按 region 分开记**（issue #133）：自动刷新要判断「这一区是否已经过期」，
   * 共用一份时间会让刚切过去的另一个区被判成新鲜而跳过刷新。
   * 它只服务自动刷新与「上次刷新」提示，**不参与**任何数据口径判断。
   */
  creditRefreshedAt: Record<Region, number>;
  // —— 国际版 ——
  global: RegionSlice;

  /** 拉取 CN 状态 + 账号（兼容既有语义）。 */
  fetchAll: () => Promise<void>;
  /** 同时拉取 CN 与 Global 的状态 + 账号。 */
  fetchAllRegions: () => Promise<void>;
  /** 仅刷新 CN 状态（兼容既有轮询钩子）。 */
  refreshStatus: (signal?: AbortSignal) => Promise<void>;
  /** 仅刷新指定 region 状态。 */
  refreshRegionStatus: (region: Region, signal?: AbortSignal) => Promise<void>;
  /**
   * 同时刷新 CN 与 Global 的状态。
   *
   * 后台轮询必须走这个入口：`status.current` 决定卡片上的「当前账号」标记，
   * 只轮询 CN 会让国际版的状态停留在首屏快照上——切换国际账号后标记不会跟着走。
   */
  refreshAllStatus: (signal?: AbortSignal) => Promise<void>;
  deleteAccount: (id: string, region?: Region) => Promise<void>;
  /** Fetch credits only for ids not already cached. */
  ensureCredits: (accountIds: string[], region?: Region) => Promise<void>;
  /** Force-refresh credits. `silent` skips toolbar/card loading flicker (timer). */
  refreshCredits: (
    accountIds: string[],
    opts?: { silent?: boolean; region?: Region },
  ) => Promise<void>;
  importLocal: (region?: Region) => Promise<AccountMeta>;
  reconcileAccounts: (region?: Region) => Promise<void>;
  /** 两个 region 的账号列表一起重拉（60s 轮询用；不设 loading）。issue #171。 */
  reconcileAllAccounts: () => Promise<void>;
}

/** 轮询重拉账号列表的 in-flight 去重：避免与页面加载 / 相邻 tick 并发时旧列表覆盖新列表。 */
let accountsReconcileInflight: Promise<void> | null = null;

async function loadRegion(region: Region): Promise<void> {
  useAccountsStore.setState((s) => regionPatch(s, region, { loading: true, error: null }));
  try {
    const [status, { accounts }] = await Promise.all([fetchStatus(region), api.getAccounts(region)]);
    useAccountsStore.setState((s) => regionPatch(s, region, { status, accounts, loading: false }));
  } catch (e) {
    useAccountsStore.setState((s) => regionPatch(s, region, { error: api.asError(e), loading: false }));
  }
}

export const useAccountsStore = create<AccountsState>((set, get) => ({
  ...emptySlice(),
  creditRefreshedAt: { cn: 0, global: 0 },
  global: emptySlice(),

  async fetchAll() {
    await loadRegion("cn");
  },

  async fetchAllRegions() {
    await Promise.all([loadRegion("cn"), loadRegion("global")]);
  },

  async refreshStatus(signal) {
    try {
      const status = await fetchStatus("cn");
      if (!signal?.aborted) set({ status });
    } catch {
      // 后台探测失败时保留最后一次成功状态，下一轮轮询继续尝试。
    }
  },

  async refreshRegionStatus(region, signal) {
    try {
      const status = await fetchStatus(region);
      if (!signal?.aborted) set((s) => regionPatch(s, region, { status }));
    } catch {
      // 保留最后一次成功状态。
    }
  },

  async refreshAllStatus(signal) {
    // 两个 region 各自独立：一个失败不影响另一个（`refreshRegionStatus` 内部已吞掉错误）。
    await Promise.all([
      get().refreshStatus(signal),
      get().refreshRegionStatus("global", signal),
    ]);
  },

  async deleteAccount(id, region = "cn") {
    const sliceBefore = selectRegionSlice(get(), region);
    const target = sliceBefore.accounts.find((a) => a.id === id);
    await api.deleteAccount(id, region);
    if (target?.uid) suppressAutoImport(region, target.uid);
    if (target?.id) suppressAutoImport(region, target.id);
    if (target && sliceBefore.status?.current?.uid && isWorkbuddyCurrent(target, sliceBefore.status.current)) {
      suppressAutoImport(region, sliceBefore.status.current.uid);
    }
    creditInflight[region].delete(id);
    set((s) => {
      const slice = selectRegionSlice(s, region);
      const nextCredits = { ...slice.creditMap };
      const nextLoading = { ...slice.creditLoadingMap };
      delete nextCredits[id];
      delete nextLoading[id];
      return regionPatch(s, region, {
        accounts: slice.accounts.filter((a) => a.id !== id),
        creditMap: nextCredits,
        creditLoadingMap: nextLoading,
      });
    });
  },

  async ensureCredits(accountIds, region = "cn") {
    await loadCredits(accountIds, false, false, region);
  },

  async refreshCredits(accountIds, opts) {
    await loadCredits(accountIds, true, opts?.silent === true, opts?.region ?? "cn");
  },

  async importLocal(region = "cn") {
    const res = await api.importLocal(region);
    if (res.account?.uid) unsuppressAutoImport(region, res.account.uid);
    if (res.account?.id) unsuppressAutoImport(region, res.account.id);
    await get().reconcileAccounts(region);
    return res.account;
  },

  async reconcileAccounts(region = "cn") {
    const { accounts } = await api.getAccounts(region);
    set((s) => regionPatch(s, region, { accounts }));
  },

  async reconcileAllAccounts() {
    // 与 `refreshAllStatus` 同形：两个 region 各自独立，一个失败不影响另一个。
    // 只写 accounts、不设 loading（60s 轮询不该闪骨架屏）；逐 region 吞错保留旧值。
    if (accountsReconcileInflight) return accountsReconcileInflight;
    const inflight = Promise.all([
      get().reconcileAccounts("cn").catch(() => {}),
      get().reconcileAccounts("global").catch(() => {}),
    ])
      .then(() => undefined)
      .finally(() => {
        accountsReconcileInflight = null;
      });
    accountsReconcileInflight = inflight;
    return inflight;
  },
}));

async function loadCredits(accountIds: string[], force: boolean, silent: boolean, region: Region) {
  const ids = [...new Set(accountIds.filter(Boolean))];
  if (ids.length === 0) return;

  const state = useAccountsStore.getState();
  const slice = selectRegionSlice(state, region);
  const inflight = creditInflight[region];
  // ★ 去重键是「在飞 Promise」而不是 Set<id>：同一账号已在飞时不再发起第二次上游请求
  //   （force 也一样 —— 旧实现 force 绕过 inflight，多个组件同时刷新会并发打 3 次；
  //   日志里「同一账号 0.5s 内 3 次积分成功」就是这么来的）。已在飞的直接等它收敛。
  const already = ids.filter((id) => inflight.has(id));
  const toFetch = force
    ? ids.filter((id) => !inflight.has(id))
    : ids.filter((id) => slice.creditMap[id] === undefined && !inflight.has(id));
  if (toFetch.length === 0) {
    await Promise.all(already.map((id) => inflight.get(id)));
    return;
  }

  if (!silent) {
    useAccountsStore.setState((s) => {
      const cur = selectRegionSlice(s, region);
      const creditLoadingMap = { ...cur.creditLoadingMap };
      for (const id of toFetch) creditLoadingMap[id] = true;
      return regionPatch(s, region, {
        creditLoadingMap,
        refreshingCredits: force ? true : cur.refreshingCredits,
      });
    });
  }

  const write = (id: string, r: CreditExpiry) =>
    useAccountsStore.setState((s) => {
      const cur = selectRegionSlice(s, region);
      return regionPatch(s, region, {
        creditMap: { ...cur.creditMap, [id]: r },
        creditLoadingMap: silent ? cur.creditLoadingMap : { ...cur.creditLoadingMap, [id]: false },
      });
    });

  const started = toFetch.map((id, index) => {
    let task: Promise<void>;
    task = (async () => {
      // 起步错峰：批量取积分不再同一毫秒全部发出（同秒同 IP 多号是最显眼的聚合特征）。
      const delay = creditStaggerDelayMs(index);
      if (delay > 0) await sleepMs(delay);
      const result = await fetchCreditExpiry(id, region);
      write(id, result);
      // 启动瞬间桌面守卫可能仍在用 Electron 探针解锁信封凭据：首轮会拿到
      // encrypted_credential。延迟重试一次，解锁完成后卡片自动恢复为明文数据。
      if (!result.ok && result.reason === ENCRYPTED_CREDENTIAL_REASON) {
        setTimeout(() => {
          void fetchCreditExpiry(id, region).then((retry) => {
            if (retry.ok) write(id, retry);
          }).catch(() => {});
        }, 2500);
      }
    })().finally(() => {
      // 只清掉自己，避免把后来者误删。
      if (inflight.get(id) === task) inflight.delete(id);
    });
    inflight.set(id, task);
    return task;
  });

  await Promise.all([...started, ...already.map((id) => inflight.get(id) ?? Promise.resolve())]);

  useAccountsStore.setState((s) => {
    const cur = selectRegionSlice(s, region);
    return regionPatch(s, region, {
      refreshingCredits: silent ? cur.refreshingCredits : force ? false : cur.refreshingCredits,
    });
  });

  // 「上一次取数时间」按 region 记（自动刷新判过期 + 界面「上次刷新」提示共用这一份）。
  useAccountsStore.setState((s) => ({
    creditRefreshedAt: { ...s.creditRefreshedAt, [region]: Date.now() },
  }));
}
