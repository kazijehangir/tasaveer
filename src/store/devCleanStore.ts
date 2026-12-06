import { create } from 'zustand';
import { listen } from '@tauri-apps/api/event';

export type DevCleanStatus = 'idle' | 'scanning' | 'cleaning' | 'success' | 'error';
export type DevRisk = 'Safe' | 'Caution';
export type DevPlatform = 'ios' | 'android' | 'other';

export interface DevCacheItem {
    path: string;
    label: string;
    size_bytes: number;
    risk: DevRisk;
    note: string | null;
    udid: string | null;
    modified_secs: number | null;
}

export interface DevCacheCategory {
    id: string;
    title: string;
    platform: DevPlatform;
    description: string;
    regenerates: string;
    items: DevCacheItem[];
    total_bytes: number;
}

export interface DevScanReport {
    categories: DevCacheCategory[];
    total_bytes: number;
    warnings: string[];
}

export interface DevCleanResult {
    removed_count: number;
    freed_bytes: number;
    skipped: string[];
    errors: string[];
    permanent: boolean;
}

export interface CleanTarget {
    category_id: string;
    path: string;
    udid: string | null;
    size_bytes: number;
}

export interface DevCleanProgress {
    current: number;
    total: number;
    phase: string;
    currentFile: string;
}

interface DevCleanProgressEvent {
    id: string;
    phase: string;
    current: number;
    total: number;
    current_file: string;
}

export type FreeSpaceView = 'archive' | 'dev';

interface DevCleanState {
    /** Which tab of the Free Space page is showing. */
    view: FreeSpaceView;
    setView: (view: FreeSpaceView) => void;
    projectRoots: string[];
    status: DevCleanStatus;
    operationId: string | null;
    report: DevScanReport | null;
    /** Selected item paths. */
    selected: Record<string, boolean>;
    permanent: boolean;
    logs: string[];
    progress: DevCleanProgress | null;

    setProjectRoots: (roots: string[]) => void;
    setReport: (report: DevScanReport | null) => void;
    setPermanent: (permanent: boolean) => void;
    setSelected: (paths: string[], value: boolean) => void;
    clearSelection: () => void;
    selectAllSafe: () => void;
    addLog: (msg: string) => void;
    clearLogs: () => void;
    beginOperation: (status: DevCleanStatus, operationId: string) => void;
    endOperation: (status: DevCleanStatus) => void;
}

export const useDevCleanStore = create<DevCleanState>((set, get) => ({
    view: 'archive',
    setView: (view) => set({ view }),
    projectRoots: [],
    status: 'idle',
    operationId: null,
    report: null,
    selected: {},
    permanent: false,
    logs: [],
    progress: null,

    setProjectRoots: (projectRoots) => set({ projectRoots }),
    setReport: (report) => {
        // Drop selections for paths that are no longer in the report.
        const present = new Set(report?.categories.flatMap((c) => c.items.map((i) => i.path)) ?? []);
        const selected = Object.fromEntries(
            Object.entries(get().selected).filter(([p, v]) => v && present.has(p))
        );
        set({ report, selected });
    },
    setPermanent: (permanent) => set({ permanent }),
    setSelected: (paths, value) =>
        set((s) => {
            const selected = { ...s.selected };
            for (const p of paths) {
                if (value) selected[p] = true;
                else delete selected[p];
            }
            return { selected };
        }),
    clearSelection: () => set({ selected: {} }),
    selectAllSafe: () =>
        set((s) => {
            const selected: Record<string, boolean> = {};
            for (const c of s.report?.categories ?? []) {
                for (const i of c.items) if (i.risk === 'Safe') selected[i.path] = true;
            }
            return { selected };
        }),
    addLog: (msg) =>
        set((s) => ({ logs: [...s.logs, `[${new Date().toLocaleTimeString()}] ${msg}`] })),
    clearLogs: () => set({ logs: [] }),
    beginOperation: (status, operationId) => set({ status, operationId, progress: null }),
    endOperation: (status) => set({ status, operationId: null, progress: null }),
}));

/** Categories removed through their own CLI (simctl / container) — never via the Trash. */
export const TOOL_MANAGED_CATEGORIES = ['ios_simulators', 'ios_sim_runtimes', 'apple_container'];

/** Selected items as backend clean targets, plus their total size. */
export function selectedTargets(
    report: DevScanReport | null,
    selected: Record<string, boolean>
): { targets: CleanTarget[]; bytes: number; cautionCount: number; toolCount: number } {
    const targets: CleanTarget[] = [];
    let bytes = 0;
    let cautionCount = 0;
    let toolCount = 0;
    for (const c of report?.categories ?? []) {
        for (const i of c.items) {
            if (!selected[i.path]) continue;
            targets.push({ category_id: c.id, path: i.path, udid: i.udid, size_bytes: i.size_bytes });
            bytes += i.size_bytes;
            if (i.risk === 'Caution') cautionCount++;
            if (TOOL_MANAGED_CATEGORIES.includes(c.id)) toolCount++;
        }
    }
    return { targets, bytes, cautionCount, toolCount };
}

let listenersInitialized = false;

export function ensureDevCleanListeners(): void {
    if (listenersInitialized) return;
    listenersInitialized = true;

    listen<DevCleanProgressEvent>('devclean-progress', (event) => {
        const { operationId, addLog } = useDevCleanStore.getState();
        if (!operationId || event.payload.id !== operationId) return;
        const { phase, current, total, current_file } = event.payload;
        useDevCleanStore.setState({
            progress: { phase, current, total, currentFile: current_file },
        });
        if (phase === 'discovering' && current_file) addLog(current_file);
        if (phase === 'cleaning' && current_file && current < total) {
            addLog(`Removing [${current + 1}/${total}]: ${current_file}`);
        }
    }).catch((err) => console.error('Failed to listen for devclean-progress:', err));
}
