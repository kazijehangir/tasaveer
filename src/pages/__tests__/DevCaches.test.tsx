import { describe, it, expect, vi, beforeEach, Mock } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { DevCaches, formatAge, formatSize } from "../DevCaches";
import { useDevCleanStore, selectedTargets, DevScanReport } from "../../store/devCleanStore";

const mockInvoke = invoke as Mock;
const GB = 1024 ** 3;

const report: DevScanReport = {
  total_bytes: 13 * GB,
  warnings: ["Xcode is running — quit it before clearing DerivedData or Xcode caches."],
  categories: [
    {
      id: "xcode_derived_data",
      title: "Xcode DerivedData",
      platform: "ios",
      description: "Intermediate build products.",
      regenerates: "Rebuilt on the next build.",
      total_bytes: 5 * GB,
      items: [
        { path: "/h/DD/App-x", label: "App", size_bytes: 5 * GB, risk: "Safe", note: null, udid: null, modified_secs: null },
      ],
    },
    {
      id: "android_avds",
      title: "Android emulators (AVDs)",
      platform: "android",
      description: "Virtual devices.",
      regenerates: "Recreate in Device Manager.",
      total_bytes: 8 * GB,
      items: [
        { path: "/h/.android/avd/Pixel.avd", label: "Pixel 9a", size_bytes: 8 * GB, risk: "Caution", note: null, udid: null, modified_secs: null },
      ],
    },
  ],
};

describe("DevCaches", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useDevCleanStore.setState({
      view: "dev",
      projectRoots: ["/h/dev"],
      status: "idle",
      operationId: null,
      report: null,
      selected: {},
      permanent: false,
      logs: [],
      progress: null,
    });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === "scan_dev_caches") return Promise.resolve(report);
      if (cmd === "clean_dev_caches")
        return Promise.resolve({ removed_count: 1, freed_bytes: 5 * GB, skipped: [], errors: [], permanent: false });
      if (cmd === "default_project_roots") return Promise.resolve([]);
      return Promise.resolve(null);
    });
  });

  it("scans and shows categories grouped by platform with warnings", async () => {
    render(<DevCaches />);
    await userEvent.click(screen.getByRole("button", { name: /^scan$/i }));

    await waitFor(() => expect(screen.getByText("Xcode DerivedData")).toBeInTheDocument());
    expect(mockInvoke).toHaveBeenCalledWith("scan_dev_caches", expect.objectContaining({ projectRoots: ["/h/dev"] }));
    expect(screen.getByText("iOS / Xcode")).toBeInTheDocument();
    expect(screen.getByText("Android / Gradle")).toBeInTheDocument();
    expect(screen.getByText(/Xcode is running/)).toBeInTheDocument();
    expect(screen.getByText("13 GB")).toBeInTheDocument();
  });

  it("'Select all safe' skips caution items and cleaning sends only selected targets", async () => {
    useDevCleanStore.setState({ report });
    render(<DevCaches />);

    await userEvent.click(screen.getByRole("button", { name: /select all safe/i }));
    expect(screen.getByTestId("selected-size")).toHaveTextContent("5 GB");

    await userEvent.click(screen.getByRole("button", { name: /clean selected/i }));
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: /move to trash/i }));

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("clean_dev_caches", {
        targets: [{ category_id: "xcode_derived_data", path: "/h/DD/App-x", udid: null, size_bytes: 5 * GB }],
        permanent: false,
        operationId: expect.stringMatching(/^devclean_/),
      })
    );
    // Rescans after cleaning.
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith("scan_dev_caches", expect.anything()));
  });

  it("warns about caution items in the confirm dialog and supports permanent delete", async () => {
    useDevCleanStore.setState({ report, selected: { "/h/.android/avd/Pixel.avd": true } });
    render(<DevCaches />);

    await userEvent.click(screen.getByRole("button", { name: /clean selected/i }));
    expect(screen.getByText(/marked/)).toHaveTextContent("1 selected item is marked Caution");
    await userEvent.click(screen.getByLabelText(/delete permanently/i));
    await userEvent.click(screen.getByRole("button", { name: /^delete permanently$/i }));

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("clean_dev_caches", expect.objectContaining({ permanent: true }))
    );
  });

  it("loads default project roots when none are saved", async () => {
    useDevCleanStore.setState({ projectRoots: [] });
    mockInvoke.mockImplementation((cmd: string) =>
      Promise.resolve(cmd === "default_project_roots" ? ["/h/Developer"] : null)
    );
    render(<DevCaches />);
    await waitFor(() => expect(screen.getByText("/h/Developer")).toBeInTheDocument());
  });
});

describe("devCleanStore helpers", () => {
  it("selectedTargets sums sizes and counts caution/tool-managed items", () => {
    const r: DevScanReport = {
      ...report,
      categories: [
        ...report.categories,
        {
          id: "ios_simulators",
          title: "iOS Simulators",
          platform: "ios",
          description: "",
          regenerates: "",
          total_bytes: GB,
          items: [{ path: "/h/sim/U", label: "iPhone", size_bytes: GB, risk: "Caution", note: null, udid: "U", modified_secs: null }],
        },
      ],
    };
    const s = selectedTargets(r, { "/h/DD/App-x": true, "/h/sim/U": true });
    expect(s.targets).toHaveLength(2);
    expect(s.bytes).toBe(6 * GB);
    expect(s.cautionCount).toBe(1);
    expect(s.toolCount).toBe(1);
  });

  it("setReport drops selections that disappeared", () => {
    useDevCleanStore.setState({ selected: { "/gone": true, "/h/DD/App-x": true } });
    useDevCleanStore.getState().setReport(report);
    expect(useDevCleanStore.getState().selected).toEqual({ "/h/DD/App-x": true });
  });

  it("formats sizes and ages", () => {
    expect(formatSize(0)).toBe("0 B");
    expect(formatSize(1536)).toBe("1.5 KB");
    expect(formatSize(2.5 * GB)).toBe("2.5 GB");
    const now = Date.UTC(2026, 11, 6) ;
    expect(formatAge(null, now)).toBeNull();
    expect(formatAge(now / 1000 - 3 * 86400, now)).toBe("3 days ago");
    expect(formatAge(now / 1000 - 400 * 86400, now)).toBe("1 yr ago");
  });
});
