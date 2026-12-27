import { useEffect } from "react";
import { listen } from "@tauri-apps/api/event";

import * as api from "@/lib/api";
import type { Region } from "@/lib/types";
import { selectRegionSlice, useAccountsStore } from "@/stores/accounts";

/** 后端桌面独占守卫在冻结集合变化时发出的事件（冻结 / 解冻都会触发）。 */
export const DESKTOP_GUARD_CHANGED_EVENT = "desktop-guard-changed";

const REGIONS: readonly Region[] = ["cn", "global"] as const;

/**
 * 订阅守卫变化：WorkBuddy 启动 / 退出后，后台 2.5s 内完成冻结 / 解冻，
 * 这里立刻刷新运行状态与各账号积分，无需用户手动点「刷新」。
 */
export function useDesktopGuardRefresh() {
  useEffect(() => {
    if (api.isWebui()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let timer: number | undefined;

    const flush = () => {
      timer = undefined;
      if (disposed) return;
      const store = useAccountsStore.getState();
      void store.refreshAllStatus();
      void store.reconcileAllAccounts();
      for (const region of REGIONS) {
        const ids = selectRegionSlice(store, region).accounts.map((account) => account.id);
        if (ids.length > 0) void store.refreshCredits(ids, { silent: true, region });
      }
    };

    // 两个 region 可能在同一 tick 各发一次事件：合并成一轮刷新。
    const schedule = () => {
      if (timer !== undefined) return;
      timer = window.setTimeout(flush, 150);
    };

    void listen(DESKTOP_GUARD_CHANGED_EVENT, schedule)
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      unlisten?.();
    };
  }, []);
}
