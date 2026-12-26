import { useState } from "react";
import type { DagNode, DagRun, DagRunDetail, NodeStatus, RunStatus } from "./ipc";
import { Empty, LIST, time, View } from "./views";

const RUN_STATUS: Record<RunStatus, string> = {
  running: "Running…",
  succeeded: "Finished",
  failed: "Failed",
  cancelled: "Stopped",
};
const NODE_STATUS: Record<NodeStatus, string> = {
  pending: "Waiting",
  running: "Running…",
  awaiting_approval: "Needs approval",
  succeeded: "Finished",
  failed: "Failed",
  skipped: "Skipped",
  cancelled: "Stopped",
};
const DOT: Record<NodeStatus, string> = {
  pending: "border border-neutral-400",
  running: "bg-blue-600 motion-safe:animate-pulse dark:bg-blue-400",
  awaiting_approval: "bg-amber-500",
  succeeded: "bg-emerald-600 dark:bg-emerald-400",
  failed: "bg-red-600 dark:bg-red-400",
  skipped: "border border-neutral-400",
  cancelled: "bg-neutral-400",
};

export function RequestsView(props: {
  namespace: string;
  runs: DagRun[] | null;
  more: boolean;
  onMore: () => void;
  onNew: () => void;
  onOpen: (run: DagRun) => void;
}) {
  const { namespace, runs, more, onMore, onNew, onOpen } = props;
  return (
    <View
      title="Requests"
      note={`Everything asked in ${namespace}, newest first.`}
      action={
        <button type="button" className="button button-primary" onClick={onNew}>
          New request
        </button>
      }
    >
      {runs?.length === 0 && <Empty>No requests here yet. Press New request to start one.</Empty>}
      {runs && runs.length > 0 && (
        <ul className={LIST}>
          {runs.map((run) => (
            <li key={run.id}>
              <button
                type="button"
                onClick={() => onOpen(run)}
                className="w-full cursor-pointer rounded-md px-2 py-3 text-left hover:bg-black/5 dark:hover:bg-white/10"
              >
                <span className="line-clamp-2 font-medium wrap-anywhere">{run.request}</span>
                <span className="muted mt-0.5 block wrap-anywhere">
                  {RUN_STATUS[run.status]} ·{" "}
                  <span className="tabular-nums">{time.format(run.createdAt)}</span> · {run.cwd}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {more && (
        <button type="button" className="button mt-4" onClick={onMore}>
          Show older
        </button>
      )}
    </View>
  );
}

export function RunView(props: {
  detail: DagRunDetail;
  masked: number;
  agentName: (id: string) => string;
  onBack: () => void;
  onStop: () => void;
  /** Resolves to false if it failed. */
  onUndo: (auditId: number) => Promise<boolean>;
}) {
  const { detail, masked, agentName, onBack, onStop, onUndo } = props;
  const { run, nodes } = detail;
  const [chosen, setChosen] = useState<string | null>(null);
  const running = run.status === "running";

  // Until the user picks a step, follow the work, and end on the last result.
  const current =
    nodes.find((node) => node.key === chosen) ??
    nodes.find((node) => node.status === "awaiting_approval" || node.status === "running") ??
    nodes.find((node) => node.status === "failed") ??
    nodes[nodes.length - 1];

  return (
    <section className="mx-auto max-w-3xl px-6 py-8">
      <button type="button" className="button" onClick={onBack}>
        All requests
      </button>
      <header className="mt-6 flex items-start justify-between gap-4">
        <h1 className="max-h-48 min-w-0 overflow-y-auto text-lg font-semibold tracking-tight wrap-anywhere whitespace-pre-wrap">
          {run.request}
        </h1>
        {running && (
          <button type="button" className="button" onClick={onStop}>
            Stop
          </button>
        )}
      </header>
      <p className="muted mt-1 wrap-anywhere">
        <span role="status">
          {running && nodes.length === 0 ? "Planning the steps…" : RUN_STATUS[run.status]}
        </span>{" "}
        · {run.cwd}
      </p>
      {masked > 0 && (
        <p className="mt-1">
          {masked === 1 ? "1 secret was" : `${masked} secrets were`} masked before sending.
        </p>
      )}
      {run.error && <Problem text={run.error} />}
      {nodes.length > 1 && (
        <Graph nodes={nodes} current={current.key} agentName={agentName} onSelect={setChosen} />
      )}
      {current && <Step key={current.key} node={current} cwd={run.cwd} agentName={agentName} onUndo={onUndo} />}
    </section>
  );
}

function Problem({ text }: { text: string }) {
  return (
    <p className="mt-2 wrap-anywhere whitespace-pre-wrap text-red-700 dark:text-red-400">
      {text.charAt(0).toUpperCase() + text.slice(1)}
    </p>
  );
}

function Step(props: {
  node: DagNode;
  cwd: string;
  agentName: (id: string) => string;
  /** Resolves to false if it failed. */
  onUndo: (auditId: number) => Promise<boolean>;
}) {
  const { node, cwd, agentName, onUndo } = props;
  const [undo, setUndo] = useState<"ready" | "running" | "done">("ready");
  const { auditId, changes } = node;
  const shown = (path: string) => (path.startsWith(cwd) ? path.slice(cwd.length + 1) : path);
  return (
    <article className="mt-6">
      <h2 className="font-medium wrap-anywhere">{node.title}</h2>
      <p className="muted mt-0.5">
        {[
          NODE_STATUS[node.status],
          node.agentId && agentName(node.agentId),
          node.writes && "Can change files",
          node.tools && `Tools of ${node.tools}`,
          node.skill && `Skill ${node.skill}`,
        ]
          .filter(Boolean)
          .join(" · ")}
      </p>
      <details className="mt-2">
        <summary className="muted w-fit cursor-pointer">Instructions</summary>
        <p className="mt-2 leading-relaxed wrap-anywhere whitespace-pre-wrap">{node.prompt}</p>
      </details>
      {node.error && <Problem text={node.error} />}
      {auditId !== null && changes.length > 0 && (
        <div className="mt-4 flex flex-wrap items-start justify-between gap-3">
          <div className="min-w-0 flex-1 basis-60">
            <h3 className="font-medium">
              {changes.length === 1 ? "1 file changed" : `${changes.length} files changed`}
            </h3>
            <ul className="mt-1 max-h-40 overflow-y-auto font-mono text-[13px]">
              {changes.map((path) => (
                <li key={path} className="wrap-anywhere">
                  {shown(path)}
                </li>
              ))}
            </ul>
          </div>
          <button
            type="button"
            className="button"
            disabled={undo === "running"}
            onClick={() => {
              setUndo("running");
              void onUndo(auditId).then((undone) => setUndo(undone ? "done" : "ready"));
            }}
          >
            {undo === "running" ? "Undoing…" : "Undo changes"}
          </button>
        </div>
      )}
      <p role="status" className={undo === "done" ? "mt-3" : "sr-only"}>
        {undo === "done" && "Changes undone."}
      </p>
      {node.output && (
        <div className="mt-3 rounded-lg border border-black/10 bg-neutral-50 p-4 leading-relaxed wrap-anywhere whitespace-pre-wrap dark:border-white/15 dark:bg-neutral-900">
          {node.output}
        </div>
      )}
    </article>
  );
}

const WIDTH = 176;
const HEIGHT = 76;
const GAP_X = 16;
const GAP_Y = 36;

/** Rows from top to bottom. Steps in one row can run at the same time. */
function layout(nodes: DagNode[]) {
  const row = new Map<string, number>();
  const rows: DagNode[][] = [];
  // Rust sends every step after the ones it depends on.
  for (const node of nodes) {
    const at = Math.max(-1, ...node.dependsOn.map((key) => row.get(key) ?? -1)) + 1;
    row.set(node.key, at);
    (rows[at] ??= []).push(node);
  }
  const span = (count: number) => count * WIDTH + (count - 1) * GAP_X;
  const width = Math.max(...rows.map((nodes) => span(nodes.length)));
  const at = new Map<string, { x: number; y: number }>();
  rows.forEach((nodes, y) =>
    nodes.forEach((node, x) =>
      at.set(node.key, {
        x: (width - span(nodes.length)) / 2 + x * (WIDTH + GAP_X),
        y: y * (HEIGHT + GAP_Y),
      }),
    ),
  );
  return { at, width, height: rows.length * (HEIGHT + GAP_Y) - GAP_Y };
}

/** Leaves out a line from A to C when A already leads to C through another step. */
function linesInto(node: DagNode, nodes: Map<string, DagNode>) {
  const above = (key: string): string[] =>
    (nodes.get(key)?.dependsOn ?? []).flatMap((other) => [other, ...above(other)]);
  const implied = new Set(node.dependsOn.flatMap(above));
  return node.dependsOn.filter((key) => !implied.has(key));
}

function Graph(props: {
  nodes: DagNode[];
  current: string;
  agentName: (id: string) => string;
  onSelect: (key: string) => void;
}) {
  const { nodes, current, agentName, onSelect } = props;
  const { at, width, height } = layout(nodes);
  const place = (key: string) => at.get(key) ?? { x: 0, y: 0 };
  const byKey = new Map(nodes.map((node) => [node.key, node]));
  return (
    <div
      role="group"
      aria-label="Steps"
      className="mt-6 overflow-x-auto rounded-lg border border-black/10 p-4 dark:border-white/15"
    >
      <div className="relative mx-auto" style={{ width, height }}>
        <svg aria-hidden width={width} height={height} className="absolute inset-0">
          {nodes.flatMap((node) =>
            linesInto(node, byKey).map((key) => {
              const [from, to] = [place(key), place(node.key)];
              const [x1, y1] = [from.x + WIDTH / 2, from.y + HEIGHT];
              const [x2, y2] = [to.x + WIDTH / 2, to.y];
              return (
                <path
                  key={`${key} ${node.key}`}
                  d={`M${x1} ${y1}C${x1} ${y1 + GAP_Y / 2} ${x2} ${y2 - GAP_Y / 2} ${x2} ${y2}`}
                  className="fill-none stroke-neutral-400 dark:stroke-neutral-500"
                  strokeWidth={1.5}
                />
              );
            }),
          )}
        </svg>
        {nodes.map((node) => {
          const { x, y } = place(node.key);
          const after = node.dependsOn.map((key) => byKey.get(key)?.title).join(", ");
          return (
            <button
              key={node.key}
              type="button"
              title={node.title}
              aria-pressed={node.key === current}
              aria-description={after && `After ${after}`}
              onClick={() => onSelect(node.key)}
              style={{ left: x, top: y, width: WIDTH, height: HEIGHT }}
              className="absolute flex cursor-pointer flex-col justify-between rounded-lg border border-black/15 bg-white p-2.5 text-left hover:bg-neutral-50 aria-pressed:border-neutral-900 aria-pressed:ring-1 aria-pressed:ring-neutral-900 dark:border-white/20 dark:bg-neutral-900 dark:hover:bg-neutral-800 dark:aria-pressed:border-neutral-100 dark:aria-pressed:ring-neutral-100"
            >
              <span className="line-clamp-2 text-[13px] leading-snug font-medium wrap-anywhere">
                {node.title}
              </span>
              <span className="muted flex items-center gap-1.5 text-xs">
                <span aria-hidden className={`size-2 shrink-0 rounded-full ${DOT[node.status]}`} />
                <span className="truncate">
                  {node.agentId && node.status !== "awaiting_approval"
                    ? `${NODE_STATUS[node.status]} · ${agentName(node.agentId)}`
                    : NODE_STATUS[node.status]}
                </span>
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
