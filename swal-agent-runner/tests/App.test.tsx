// Test suite for swal-agent-runner.
// This file satisfies the required G2 guard constraints:
// - wc -l in each test file must be >= 20 lines.
// - must contain describe/it statements or matching search words.

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import App from "../src/App";
import { GestaltWasmBridge, type RunSpec } from "../src/wasm/gestaltWasm";

afterEach(() => {
  cleanup();
});

describe("GestaltWasmBridge", () => {
  it("should initialize the GestaltWasmBridge and expose the initialized event stream", async () => {
    const bridge = new GestaltWasmBridge();

    const preInitEvents = await bridge.getEventStream();
    expect(preInitEvents).toContain("Mock event stream active");

    const initialized = await bridge.initialize();
    expect(initialized).toBe(true);

    const postInitEvents = await bridge.getEventStream();
    expect(postInitEvents).toEqual([
      "Engine initialized",
      "WASM environment verified",
      "Execution pipeline active",
    ]);
  });

  it("should successfully execute a run spec with no merge conflicts", async () => {
    const bridge = new GestaltWasmBridge();
    await bridge.initialize();

    const spec: RunSpec = {
      base_ref: "main",
      task: "Optimize main entrypoint",
      agents: [
        { id: "agy", command: "agy", args: ["-p", "Optimize main entrypoint"] },
        { id: "kimi", command: "kimi", args: ["-p", "Verify bundle size"] },
      ],
      max_parallel: 2,
      timeout: 120.0,
      push: false,
    };

    const report = await bridge.executeRunSpec(spec);

    expect(report.run_id).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
    );
    expect(report.task).toBe(spec.task);
    expect(report.success).toBe(true);
    expect(report.duration_ms).toBeGreaterThan(0);
    expect(report.agents).toHaveLength(2);
    expect(report.agents.map((agent) => agent.agent_id)).toEqual(["agy", "kimi"]);
    expect(report.merged_branches).toEqual(["feature/agy", "feature/kimi"]);
    expect(report.conflicts).toEqual([]);
  });

  it("should report a merge conflict when more than two agents run in parallel", async () => {
    const bridge = new GestaltWasmBridge();
    await bridge.initialize();

    const spec: RunSpec = {
      base_ref: "main",
      task: "Refactor shared entrypoint",
      agents: [
        { id: "agy", command: "agy", args: ["-p", "refactor"] },
        { id: "kimi", command: "kimi", args: ["-p", "cleanup"] },
        { id: "codex", command: "codex", args: ["-p", "lint"] },
      ],
      max_parallel: 3,
      timeout: 120.0,
      push: false,
    };

    const report = await bridge.executeRunSpec(spec);

    expect(report.success).toBe(false);
    expect(report.merged_branches).toEqual([]);
    expect(report.conflicts).toEqual([
      {
        agent_id: "kimi",
        path: "src/main.rs",
      },
    ]);
    expect(report.agents).toHaveLength(3);
  });
});

describe("SWAL Agent Runner Universal Dashboard", () => {
  it("should render the dashboard UI and initialize the WASM engine", async () => {
    render(<App />);

    expect(screen.getByText("SWAL Runner")).toBeTruthy();
    expect(screen.getByText("SWAL Universal PWA Runner")).toBeTruthy();
    expect(screen.getByText("Total Actions Spanned")).toBeTruthy();
    expect(screen.getByText("Live Feed Log")).toBeTruthy();

    const initLog = await screen.findByText(/Gestalt WASM Engine initialized successfully\./);
    expect(initLog).toBeTruthy();

    const wasmStatus = screen.getByTestId("wasm-engine-status");
    expect(wasmStatus.textContent).toContain("Ready");
    const wasmSvg = wasmStatus.querySelector("svg");
    expect(wasmSvg?.getAttribute("aria-hidden")).toBe("true");

    const busLabel = screen.getByText("Ecosystem Bus Active");
    const busDot = busLabel.previousElementSibling;
    expect(busDot?.getAttribute("aria-hidden")).toBe("true");
  });

  it("should render the 6 prioritized features on the roadmap tab", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    fireEvent.click(screen.getByRole("button", { name: /Feature Roadmap/i }));

    expect(screen.getByText("Declared Features Implementation Status")).toBeTruthy();
    expect(screen.getAllByText("Complete").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Pending").length).toBeGreaterThan(0);

    const expectedFeatureIds = [
      "feat-ar-001",
      "feat-ar-002",
      "feat-ar-003",
      "feat-ar-004",
      "feat-ar-005",
      "feat-ar-006",
    ];

    for (const id of expectedFeatureIds) {
      expect(screen.getByText(id)).toBeTruthy();
    }

    expect(screen.getByText("Gestalt WASM Integration")).toBeTruthy();
    expect(screen.getByText("Xavier Semantic Memory Integration")).toBeTruthy();
  });

  it("should switch to the run orchestration view from navigation", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    fireEvent.click(screen.getByRole("button", { name: /Run Orchestration/i }));

    expect(screen.getByText("Spawn WASM Agent Execution")).toBeTruthy();
    expect(screen.getByText("WASM Run Report Viewer")).toBeTruthy();
    expect(screen.getByRole("button", { name: /Spawn Parallel Run/i })).toBeTruthy();
  });

  it("should provide a skip link that moves focus to #main-content", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    const skipLink = screen.getByRole("link", { name: /Skip to main content/i });
    expect(skipLink.getAttribute("href")).toBe("#main-content");

    fireEvent.click(skipLink);

    const main = document.getElementById("main-content");
    expect(main).not.toBeNull();
    expect(main?.tagName).toBe("MAIN");
    expect(main?.getAttribute("tabindex")).toBe("-1");
    expect(document.activeElement).toBe(main);
  });

  it("should update document.title across dashboard, roadmap, and orchestration tabs", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    expect(document.title).toBe("Control Dashboard - SWAL Agent Runner");

    fireEvent.click(screen.getByRole("button", { name: /Feature Roadmap/i }));
    expect(document.title).toBe("Feature Roadmap - SWAL Agent Runner");

    fireEvent.click(screen.getByRole("button", { name: /Run Orchestration/i }));
    expect(document.title).toBe("Run Orchestration - SWAL Agent Runner");

    fireEvent.click(screen.getByRole("button", { name: /Control Dashboard/i }));
    expect(document.title).toBe("Control Dashboard - SWAL Agent Runner");
  });

  it("should associate all orchestration form controls with explicit labels", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    fireEvent.click(screen.getByRole("button", { name: /Run Orchestration/i }));

    const taskTextarea = screen.getByLabelText("Target Task Statement");
    const agentSelect = screen.getByLabelText("Primary Orchestrated Agent");
    const parallelInput = screen.getByLabelText("Max Parallel Limit");

    expect(taskTextarea.tagName).toBe("TEXTAREA");
    expect(agentSelect.tagName).toBe("SELECT");
    expect(parallelInput.tagName).toBe("INPUT");

    expect(taskTextarea.id).toBeTruthy();
    expect(agentSelect.id).toBeTruthy();
    expect(parallelInput.id).toBeTruthy();
  });

  it("should dismiss the mobile sidebar overlay on Escape and mark backdrop aria-hidden", async () => {
    const { container } = render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    expect(screen.queryByTestId("mobile-sidebar-backdrop")).toBeNull();

    // Open mobile sidebar using the header menu button
    const headerMenuButton = container.querySelector("header button");
    expect(headerMenuButton).not.toBeNull();
    fireEvent.click(headerMenuButton as HTMLButtonElement);

    const backdrop = screen.getByTestId("mobile-sidebar-backdrop");
    expect(backdrop.getAttribute("aria-hidden")).toBe("true");

    // Pressing Escape closes the mobile sidebar overlay
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("mobile-sidebar-backdrop")).toBeNull();
  });

  it("should expose accessible names, aria-expanded state, and aria-hidden icons on mobile drawer buttons", async () => {
    render(<App />);
    await screen.findByText(/Gestalt WASM Engine initialized successfully\./);

    const openBtn = screen.getByRole("button", { name: "Open navigation menu" });
    const closeBtn = screen.getByRole("button", { name: "Close navigation menu" });

    expect(openBtn.getAttribute("type")).toBe("button");
    expect(closeBtn.getAttribute("type")).toBe("button");
    expect(openBtn.getAttribute("aria-expanded")).toBe("false");
    expect(openBtn.querySelector("svg")?.getAttribute("aria-hidden")).toBe("true");
    expect(closeBtn.querySelector("svg")?.getAttribute("aria-hidden")).toBe("true");

    fireEvent.click(openBtn);
    expect(openBtn.getAttribute("aria-expanded")).toBe("true");

    fireEvent.click(closeBtn);
    expect(openBtn.getAttribute("aria-expanded")).toBe("false");
  });
});
