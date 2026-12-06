import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { load } from "@tauri-apps/plugin-store";
import {
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Code2,
  FolderPlus,
  Hammer,
  Loader2,
  Package,
  RefreshCw,
  Smartphone,
  Trash2,
  X,
} from "lucide-react";
import {
  DevCacheCategory,
  DevCleanResult,
  DevPlatform,
  DevScanReport,
  ensureDevCleanListeners,
  selectedTargets,
  useDevCleanStore,
} from "../store/devCleanStore";

const SETTINGS_KEY = "devProjectRoots";

export function formatSize(bytes: number): string {
  if (!bytes) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(sizes.length - 1, Math.floor(Math.log(bytes) / Math.log(k)));
  return `${parseFloat((bytes / Math.pow(k, i)).toFixed(i >= 3 ? 2 : 1))} ${sizes[i]}`;
}

export function formatAge(secs: number | null, now = Date.now()): string | null {
  if (!secs) return null;
  const days = Math.floor((now / 1000 - secs) / 86400);
  if (days < 1) return "today";
  if (days === 1) return "yesterday";
  if (days < 30) return `${days} days ago`;
  if (days < 365) return `${Math.floor(days / 30)} mo ago`;
  return `${Math.floor(days / 365)} yr ago`;
}

/** Renders `code` spans from backend descriptions. */
function Inline({ text }: { text: string }) {
  return (
    <>
      {text.split("`").map((part, i) =>
        i % 2 ? (
          <code key={i} className="px-1 rounded bg-surface-secondary text-text-main">
            {part}
          </code>
        ) : (
          part
        )
      )}
    </>
  );
}

const PLATFORMS: { id: DevPlatform; title: string; icon: typeof Smartphone }[] = [
  { id: "ios", title: "iOS / Xcode", icon: Smartphone },
  { id: "android", title: "Android / Gradle", icon: Hammer },
  { id: "other", title: "Other developer tooling", icon: Package },
];

function TriCheckbox({
  checked,
  indeterminate,
  onChange,
  label,
  disabled,
}: {
  checked: boolean;
  indeterminate: boolean;
  onChange: (v: boolean) => void;
  label: string;
  disabled?: boolean;
}) {
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = indeterminate;
  }, [indeterminate]);
  return (
    <input
      ref={ref}
      type="checkbox"
      aria-label={label}
      className="w-4 h-4 accent-primary-500 cursor-pointer"
      checked={checked}
      disabled={disabled}
      onChange={(e) => onChange(e.target.checked)}
      onClick={(e) => e.stopPropagation()}
    />
  );
}

function CategoryCard({ category, disabled }: { category: DevCacheCategory; disabled: boolean }) {
  const { selected, setSelected } = useDevCleanStore();
  const [expanded, setExpanded] = useState(false);
  const paths = category.items.map((i) => i.path);
  const selCount = paths.filter((p) => selected[p]).length;
  const selBytes = category.items.filter((i) => selected[i.path]).reduce((a, i) => a + i.size_bytes, 0);
  const cautionCount = category.items.filter((i) => i.risk === "Caution").length;

  return (
    <div className="border border-border rounded-lg overflow-hidden">
      <div
        className="flex items-center gap-3 p-3 pl-4 cursor-pointer hover:bg-surface-hover/20 transition"
        onClick={() => setExpanded((e) => !e)}
      >
        <TriCheckbox
          label={`Select all ${category.title}`}
          checked={selCount === paths.length}
          indeterminate={selCount > 0 && selCount < paths.length}
          onChange={(v) => setSelected(paths, v)}
          disabled={disabled}
        />
        {expanded ? (
          <ChevronDown className="w-4 h-4 text-text-muted" />
        ) : (
          <ChevronRight className="w-4 h-4 text-text-muted" />
        )}
        <div className="flex-1 min-w-0">
          <div className="font-semibold text-text-main truncate flex items-center gap-2">
            {category.title}
            {cautionCount > 0 && (
              <span className="px-1.5 py-0.5 rounded text-[11px] font-medium bg-yellow-500/15 text-yellow-600 dark:text-yellow-400">
                Review
              </span>
            )}
          </div>
          <div className="text-xs text-text-muted truncate">
            {category.items.length} item{category.items.length === 1 ? "" : "s"}
            {selCount > 0 && ` · ${selCount} selected (${formatSize(selBytes)})`}
          </div>
        </div>
        <div className="text-sm font-semibold text-text-main tabular-nums">
          {formatSize(category.total_bytes)}
        </div>
      </div>

      {expanded && (
        <div className="bg-surface-secondary/20 border-t border-border">
          <div className="px-4 py-3 text-xs text-text-muted space-y-1">
            <p><Inline text={category.description} /></p>
            <p>
              <span className="font-semibold text-text-main">If deleted: </span>
              <Inline text={category.regenerates} />
            </p>
          </div>
          <ul className="divide-y divide-border">
            {category.items.map((item) => {
              const age = formatAge(item.modified_secs);
              return (
                <li key={item.path} className="flex items-center gap-3 px-4 py-2 hover:bg-surface-hover/10">
                  <input
                    type="checkbox"
                    aria-label={`Select ${item.label}`}
                    className="w-4 h-4 accent-primary-500 cursor-pointer"
                    checked={!!selected[item.path]}
                    disabled={disabled}
                    onChange={(e) => setSelected([item.path], e.target.checked)}
                  />
                  <div className="flex-1 min-w-0" title={item.path}>
                    <div className="text-sm text-text-main truncate flex items-center gap-2">
                      <span className="truncate">{item.label}</span>
                      {item.risk === "Caution" && (
                        <span className="shrink-0 px-1.5 py-0.5 rounded text-[11px] font-medium bg-yellow-500/15 text-yellow-600 dark:text-yellow-400">
                          Caution
                        </span>
                      )}
                    </div>
                    <div className="text-[11px] text-text-muted truncate">
                      {[item.note, age && `modified ${age}`].filter(Boolean).join(" · ")}
                    </div>
                  </div>
                  <div className="text-xs text-text-muted tabular-nums shrink-0">
                    {formatSize(item.size_bytes)}
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </div>
  );
}

export function DevCaches() {
  const {
    projectRoots,
    status,
    operationId,
    report,
    selected,
    permanent,
    logs,
    progress,
    setProjectRoots,
    setReport,
    setPermanent,
    clearSelection,
    selectAllSafe,
    addLog,
    clearLogs,
    beginOperation,
    endOperation,
  } = useDevCleanStore();
  const [showConfirm, setShowConfirm] = useState(false);
  const logsRef = useRef<HTMLDivElement>(null);

  const isBusy = status === "scanning" || status === "cleaning";
  const sel = selectedTargets(report, selected);

  useEffect(() => {
    ensureDevCleanListeners();
    if (useDevCleanStore.getState().projectRoots.length > 0) return;
    (async () => {
      try {
        const store = await load("settings.json");
        const saved = await store.get<string[]>(SETTINGS_KEY);
        if (saved && saved.length > 0) {
          setProjectRoots(saved);
          return;
        }
      } catch (err) {
        console.error("Failed to load project roots:", err);
      }
      try {
        const defaults = await invoke<string[]>("default_project_roots");
        if (defaults?.length) setProjectRoots(defaults);
      } catch (err) {
        console.error("Failed to detect project roots:", err);
      }
    })();
  }, []);

  useEffect(() => {
    // Scroll only the log box, never the page.
    const el = logsRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [logs]);

  const persistRoots = async (roots: string[]) => {
    setProjectRoots(roots);
    try {
      const store = await load("settings.json");
      await store.set(SETTINGS_KEY, roots);
      await store.save();
    } catch (err) {
      console.error("Failed to save project roots:", err);
    }
  };

  const addRoot = async () => {
    const picked = await openDialog({ directory: true, multiple: false, title: "Select a folder containing your projects" });
    if (picked && typeof picked === "string" && !projectRoots.includes(picked)) {
      persistRoots([...projectRoots, picked]);
    }
  };

  const handleScan = async () => {
    const opId = `devscan_${Date.now()}`;
    beginOperation("scanning", opId);
    clearLogs();
    addLog("Scanning for developer caches and build outputs...");
    try {
      const result = await invoke<DevScanReport>("scan_dev_caches", {
        projectRoots,
        operationId: opId,
      });
      setReport(result);
      addLog(`Found ${formatSize(result.total_bytes)} across ${result.categories.length} categories.`);
      endOperation("success");
    } catch (err) {
      addLog(`Scan failed: ${err}`);
      endOperation("error");
    }
  };

  const handleCancel = async () => {
    if (!operationId) return;
    addLog("Cancelling...");
    try {
      await invoke("cancel_operation", { operationId });
    } catch (err) {
      console.error("Failed to cancel:", err);
    }
  };

  const handleClean = async () => {
    setShowConfirm(false);
    const opId = `devclean_${Date.now()}`;
    beginOperation("cleaning", opId);
    clearLogs();
    addLog(`${permanent ? "Deleting" : "Moving to Trash"} ${sel.targets.length} items (${formatSize(sel.bytes)})...`);
    try {
      const result = await invoke<DevCleanResult>("clean_dev_caches", {
        targets: sel.targets,
        permanent,
        operationId: opId,
      });
      addLog(
        `Done. Removed ${result.removed_count} items, ${formatSize(result.freed_bytes)}` +
          (result.permanent ? " freed." : " moved to Trash — empty the Trash to reclaim the space.")
      );
      result.skipped.forEach((s) => addLog(`Skipped: ${s}`));
      result.errors.forEach((e) => addLog(`Error: ${e}`));
      clearSelection();
      endOperation(result.errors.length ? "error" : "success");
      handleScan();
    } catch (err) {
      addLog(`Cleanup failed: ${err}`);
      endOperation("error");
    }
  };

  return (
    <div className="space-y-6">
      {/* Project folders + scan */}
      <div className="glass-card p-6 space-y-4">
        <div className="flex items-start justify-between gap-4">
          <div>
            <h2 className="text-lg font-semibold flex items-center gap-2">
              <Code2 className="w-5 h-5 text-primary-400" />
              Developer Caches
            </h2>
            <p className="text-xs text-text-muted mt-1">
              Finds Xcode, simulator, Gradle, emulator and package-manager caches, plus build outputs inside your
              projects (<code>build/</code>, Rust <code>target/</code>, Unity <code>Library/</code>, <code>node_modules</code>).
              Nothing is removed until you select it and confirm.
            </p>
          </div>
          {isBusy ? (
            <button
              onClick={handleCancel}
              className="px-4 py-2 rounded bg-red-500/20 text-red-400 text-sm font-semibold hover:bg-red-500/30 transition shrink-0"
            >
              Cancel
            </button>
          ) : (
            <button onClick={handleScan} className="btn-primary flex items-center gap-2 px-6 py-2.5 shrink-0">
              <RefreshCw className="w-5 h-5" />
              {report ? "Rescan" : "Scan"}
            </button>
          )}
        </div>

        <div className="space-y-2">
          <div className="text-sm font-medium text-text-muted">Project folders to search for build outputs</div>
          <div className="flex flex-wrap gap-2">
            {projectRoots.map((root) => (
              <span
                key={root}
                className="inline-flex items-center gap-1.5 pl-3 pr-1.5 py-1 rounded-full bg-surface-secondary text-xs font-mono text-text-main border border-border"
              >
                {root}
                <button
                  aria-label={`Remove ${root}`}
                  disabled={isBusy}
                  onClick={() => persistRoots(projectRoots.filter((r) => r !== root))}
                  className="p-0.5 rounded-full hover:bg-surface-hover text-text-muted"
                >
                  <X className="w-3 h-3" />
                </button>
              </span>
            ))}
            <button
              onClick={addRoot}
              disabled={isBusy}
              className="inline-flex items-center gap-1.5 px-3 py-1 rounded-full text-xs font-medium text-primary-500 hover:bg-primary-500/10 border border-dashed border-primary-500/40 transition"
            >
              <FolderPlus className="w-3.5 h-3.5" /> Add folder
            </button>
          </div>
        </div>

        {isBusy && (
          <div className="space-y-1.5">
            <div className="flex justify-between text-xs text-text-muted">
              <span className="flex items-center gap-2">
                <Loader2 className="w-3.5 h-3.5 animate-spin" />
                {status === "scanning" ? "Scanning" : "Cleaning"}
                {progress?.currentFile ? ` — ${progress.currentFile}` : "..."}
              </span>
              {progress && progress.total > 0 && (
                <span>
                  {progress.current} / {progress.total}
                </span>
              )}
            </div>
            <div className="w-full bg-surface-secondary rounded-full h-2 overflow-hidden">
              <div
                className="bg-primary-500 h-2 rounded-full transition-all duration-300"
                style={{
                  width: progress && progress.total > 0 ? `${(progress.current / progress.total) * 100}%` : "5%",
                }}
              />
            </div>
          </div>
        )}
      </div>

      {report && report.warnings.length > 0 && (
        <div className="bg-yellow-500/10 border border-yellow-500/20 text-yellow-600 dark:text-yellow-400 p-4 rounded-lg space-y-1">
          <h3 className="font-semibold flex items-center gap-2">
            <AlertTriangle className="w-5 h-5" /> Before you clean
          </h3>
          <ul className="list-disc pl-5 text-sm space-y-0.5">
            {report.warnings.map((w, i) => (
              <li key={i}>{w}</li>
            ))}
          </ul>
        </div>
      )}

      {report && (
        <div className="glass-card p-6 flex flex-wrap items-center gap-6">
          <div>
            <div className="text-sm font-medium text-text-muted">Found</div>
            <div className="text-3xl font-extrabold text-text-main tabular-nums">{formatSize(report.total_bytes)}</div>
          </div>
          <div>
            <div className="text-sm font-medium text-text-muted">Selected</div>
            <div className="text-3xl font-extrabold text-green-500 tabular-nums" data-testid="selected-size">
              {formatSize(sel.bytes)}
            </div>
          </div>
          <div className="flex-1" />
          <div className="flex flex-wrap gap-2">
            <button onClick={selectAllSafe} disabled={isBusy} className="btn-secondary">
              Select all safe
            </button>
            <button onClick={clearSelection} disabled={isBusy || sel.targets.length === 0} className="btn-secondary">
              Clear
            </button>
            <button
              onClick={() => setShowConfirm(true)}
              disabled={isBusy || sel.targets.length === 0}
              className="px-5 py-2 bg-red-600 hover:bg-red-500 disabled:opacity-50 disabled:hover:bg-red-600 text-white rounded-lg font-semibold transition flex items-center gap-2"
            >
              <Trash2 className="w-4 h-4" /> Clean selected…
            </button>
          </div>
        </div>
      )}

      {report && report.categories.length === 0 && (
        <div className="glass-card p-6 text-sm text-text-muted">No developer caches found. Nice and tidy.</div>
      )}

      {report &&
        PLATFORMS.map(({ id, title, icon: Icon }) => {
          const cats = report.categories.filter((c) => c.platform === id);
          if (cats.length === 0) return null;
          const total = cats.reduce((a, c) => a + c.total_bytes, 0);
          return (
            <div key={id} className="glass-card p-6 space-y-3">
              <div className="flex items-center justify-between">
                <h3 className="font-semibold text-lg flex items-center gap-2">
                  <Icon className="w-5 h-5 text-primary-400" /> {title}
                </h3>
                <span className="text-sm text-text-muted tabular-nums">{formatSize(total)}</span>
              </div>
              <div className="space-y-2">
                {cats.map((c) => (
                  <CategoryCard key={c.id} category={c} disabled={isBusy} />
                ))}
              </div>
            </div>
          );
        })}

      {logs.length > 0 && (
        <div className="glass-card p-6 space-y-3">
          <h3 className="font-semibold">Activity</h3>
          <div ref={logsRef} className="max-h-48 bg-surface-secondary/40 border border-border rounded-lg p-4 font-mono text-xs overflow-y-auto space-y-1">
            {logs.map((l, i) => (
              <div key={i} className="text-text-muted">
                {l}
              </div>
            ))}
          </div>
        </div>
      )}

      {showConfirm && (
        <div className="fixed inset-0 bg-black/60 backdrop-blur-sm flex items-center justify-center p-4 z-50">
          <div className="glass-card max-w-md w-full p-6 space-y-4" role="dialog" aria-label="Confirm cleanup">
            <h3 className="text-lg font-bold text-red-400 flex items-center gap-2">
              <AlertTriangle className="w-6 h-6" /> Clean {sel.targets.length} items?
            </h3>
            <p className="text-sm text-text-muted">
              This removes <span className="font-semibold text-text-main">{formatSize(sel.bytes)}</span> of developer
              caches and build outputs.
            </p>
            {sel.cautionCount > 0 && (
              <div className="p-3 bg-yellow-500/10 border border-yellow-500/20 text-yellow-600 dark:text-yellow-400 rounded text-xs leading-relaxed">
                {sel.cautionCount} selected item{sel.cautionCount === 1 ? " is" : "s are"} marked <b>Caution</b> (e.g.
                emulators, simulators, runtimes, archives, Unity caches or <code>node_modules</code>). They can be recreated, but
                you'll lose their data or need to re-download, re-install or re-import them.
              </div>
            )}
            <div className="space-y-2 text-sm">
              <label className="flex items-start gap-2 cursor-pointer">
                <input type="radio" name="mode" checked={!permanent} onChange={() => setPermanent(false)} className="mt-1" />
                <span>
                  <span className="font-medium text-text-main">Move to Trash</span>
                  <span className="block text-xs text-text-muted">Recoverable. Space is only freed once you empty the Trash.</span>
                </span>
              </label>
              <label className="flex items-start gap-2 cursor-pointer">
                <input type="radio" name="mode" checked={permanent} onChange={() => setPermanent(true)} className="mt-1" />
                <span>
                  <span className="font-medium text-text-main">Delete permanently</span>
                  <span className="block text-xs text-text-muted">Frees the space immediately. Cannot be undone.</span>
                </span>
              </label>
            </div>
            {sel.toolCount > 0 && (
              <p className="text-xs text-text-muted">
                {sel.toolCount} item{sel.toolCount === 1 ? " is" : "s are"} removed by its own tool
                (<code>xcrun simctl</code> or <code>container</code>), which doesn't use the Trash.
              </p>
            )}
            <div className="flex justify-end gap-3 pt-2">
              <button onClick={() => setShowConfirm(false)} className="btn-secondary">
                Cancel
              </button>
              <button
                onClick={handleClean}
                className="px-5 py-2 bg-red-600 hover:bg-red-500 text-white rounded-lg font-semibold transition"
              >
                {permanent ? "Delete permanently" : "Move to Trash"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
