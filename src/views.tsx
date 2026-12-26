import { useCallback, useEffect, useState, type ReactNode } from "react";
import {
  errorMessage,
  listAuditLog,
  scanFolder,
  type AgentInfo,
  type AllowedDir,
  type AuditEntry,
  type FolderReport,
} from "./ipc";

export function isReady(agent: AgentInfo) {
  return agent.status === "ready" && agent.auth !== "signed_out";
}

export function View(props: { title: string; note: string; action?: ReactNode; children: ReactNode }) {
  return (
    <section className="mx-auto max-w-3xl px-6 py-8">
      <header className="flex flex-wrap items-start justify-between gap-x-6 gap-y-3">
        <div className="min-w-0">
          <h1 className="text-2xl font-semibold tracking-tight">{props.title}</h1>
          <p className="muted mt-1 max-w-prose">{props.note}</p>
        </div>
        {props.action}
      </header>
      <div className="mt-6">{props.children}</div>
    </section>
  );
}

export const LIST = "divide-y divide-black/10 border-y border-black/10 dark:divide-white/15 dark:border-white/15";

export function Empty({ children }: { children: ReactNode }) {
  return (
    <p className="muted rounded-lg border border-dashed border-black/20 px-4 py-8 text-center dark:border-white/25">
      {children}
    </p>
  );
}

const SIGN_IN: Record<string, string> = { claude: "claude auth login", codex: "codex login" };

function agentState(agent: AgentInfo): { label: string; help?: ReactNode } {
  switch (agent.status) {
    case "not_installed":
      return { label: "Not installed" };
    case "config_only":
      return { label: "Not installed", help: "Its settings folder is still here." };
    case "not_responding":
      return { label: "Not responding", help: "It was found but did not start within 5 seconds." };
    case "server_stopped":
      return { label: "Stopped", help: "Open Ollama, then check again." };
    case "no_model":
      return { label: "No model", help: "Download a model in Ollama, then check again." };
    case "ready":
      if (agent.auth !== "signed_out") return { label: "Ready" };
      return {
        label: "Signed out",
        help: (
          <>
            Run <code className="font-mono text-[13px]">{SIGN_IN[agent.id]}</code> in a terminal,
            then check again.
          </>
        ),
      };
  }
}

const AUTH = {
  signed_in: "Signed in",
  signed_out: null,
  api_key: "Uses an API key",
  not_required: "No account needed",
  unknown: "Sign-in not reported",
};
const CAPABILITY = { code: "Code", web_search: "Web search", local: "Runs on this computer" };

export function AgentsView(props: {
  agents: AgentInfo[] | null;
  checking: boolean;
  onCheck: () => void;
  onAsk: (agent: AgentInfo) => void;
}) {
  const { agents, checking, onCheck, onAsk } = props;
  const ready = agents?.filter(isReady).length ?? 0;
  return (
    <View
      title="Agents"
      note={agents ? `${ready} of ${agents.length} ready on this computer.` : "Looking for agents…"}
      action={
        <button type="button" className="button" disabled={checking} onClick={onCheck}>
          {checking ? "Checking…" : "Check again"}
        </button>
      }
    >
      <ul className={LIST} aria-busy={checking}>
        {agents?.map((agent) => {
          const { label, help } = agentState(agent);
          const installed = agent.binary !== null;
          const facts = [
            installed && AUTH[agent.auth],
            agent.model && `Model ${agent.model}`,
            ...agent.capabilities.map((capability) => CAPABILITY[capability]),
          ].filter(Boolean);
          return (
            <li key={agent.id} className="flex flex-wrap items-start gap-x-6 gap-y-2 py-4">
              <div className="min-w-0 flex-1 basis-60">
                <h2 className="font-medium">
                  {agent.name}
                  {agent.version && (
                    <span className="muted ml-2 font-normal tabular-nums">{agent.version}</span>
                  )}
                </h2>
                <p className="muted mt-0.5">{facts.join(" · ")}</p>
                {agent.binary && (
                  <p className="muted mt-0.5 font-mono text-xs wrap-anywhere">{agent.binary}</p>
                )}
                {help && <p className="mt-1">{help}</p>}
              </div>
              <div className="flex min-h-8 items-center gap-4">
                <span className="flex items-center gap-2">
                  <span
                    aria-hidden
                    className={`size-2 rounded-full ${
                      isReady(agent)
                        ? "bg-emerald-600 dark:bg-emerald-400"
                        : installed
                          ? "bg-amber-500"
                          : "border border-neutral-400"
                    }`}
                  />
                  {label}
                </span>
                {isReady(agent) && (
                  <button
                    type="button"
                    className="button"
                    aria-label={`Ask ${agent.name}`}
                    onClick={() => onAsk(agent)}
                  >
                    Ask
                  </button>
                )}
              </div>
            </li>
          );
        })}
      </ul>
    </View>
  );
}

export function FoldersView(props: {
  dirs: AllowedDir[];
  agents: AgentInfo[];
  onAdd: (access: AllowedDir["access"]) => void;
  onRemove: (path: string) => void;
  onError: (message: string) => void;
}) {
  const { dirs, agents, onAdd, onRemove, onError } = props;
  return (
    <View
      title="Folders"
      note="Agents can read these folders without asking. Any other folder needs your approval each time."
      action={
        <button type="button" className="button button-primary" onClick={() => onAdd("read")}>
          Add folder
        </button>
      }
    >
      {dirs.length === 0 ? (
        <Empty>No folders yet. Add one that you want agents to read.</Empty>
      ) : (
        <ul className={LIST}>
          {dirs.map((dir) => (
            <Folder
              key={dir.path}
              dir={dir}
              agents={agents}
              onRemove={() => onRemove(dir.path)}
              onError={onError}
            />
          ))}
        </ul>
      )}
      <div className="mt-8">
        <h2 className="font-medium">Let agents change files</h2>
        <p className="muted mt-1 max-w-prose">
          Choose a folder, new or already listed. Agents change files there only when you turn that
          on for a request, and you can undo what they changed.
        </p>
        <button type="button" className="button mt-3" onClick={() => onAdd("write")}>
          Choose a folder to change
        </button>
      </div>
    </View>
  );
}

function Folder(props: {
  dir: AllowedDir;
  agents: AgentInfo[];
  onRemove: () => void;
  onError: (message: string) => void;
}) {
  const { dir, agents, onRemove, onError } = props;
  const [report, setReport] = useState<FolderReport | null>(null);
  const [scanning, setScanning] = useState(false);

  async function scan() {
    setScanning(true);
    try {
      setReport(await scanFolder(dir.path));
    } catch (error) {
      onError(errorMessage(error));
    }
    setScanning(false);
  }

  return (
    <li className="py-3">
      <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-2">
        <div className="min-w-0 flex-1 basis-60">
          <p className="font-mono text-[13px] wrap-anywhere">{dir.path}</p>
          <p className="muted mt-0.5">
            {dir.access === "write" ? "Agents can read and change files" : "Agents can read"}
          </p>
        </div>
        <div className="flex gap-2">
          <button
            type="button"
            className="button"
            aria-label={`Suggest tools for ${dir.path}`}
            disabled={scanning}
            onClick={scan}
          >
            {scanning ? "Looking…" : "Suggest tools"}
          </button>
          <button
            type="button"
            className="button"
            aria-label={`Remove ${dir.path}`}
            onClick={onRemove}
          >
            Remove
          </button>
        </div>
      </div>
      <div role="status">
        {report && (
          <div className="mt-3 rounded-lg border border-black/10 bg-neutral-50 p-4 dark:border-white/15 dark:bg-neutral-900">
            {report.fields.length === 0 && <p>There are too few files here to suggest anything.</p>}
            {report.fields.map((field) => (
              <div key={field.name} className="mb-4">
                <h2 className="font-medium">
                  {field.name}
                  <span className="muted ml-2 font-normal tabular-nums">
                    {field.evidence.join(", ")}
                  </span>
                </h2>
                <ul className="mt-1 space-y-1">
                  {field.suggestions.map(({ name, agentId, reason }) => {
                    const agent = agents.find((agent) => agent.id === agentId);
                    return (
                      <li key={name}>
                        {name}
                        {agent && ` (${agentState(agent).label.toLowerCase()})`}
                        <span className="muted"> – {reason}</span>
                      </li>
                    );
                  })}
                </ul>
              </div>
            ))}
            <p className="muted text-xs">
              Based on folder names and file extensions only. Nothing left this computer.
              {!report.complete && " This folder is large, so only part of it was counted."}
            </p>
          </div>
        )}
      </div>
    </li>
  );
}

const DECISION: Record<AuditEntry["decision"], string> = {
  auto: "Allowed by rule",
  pending: "Asked you",
  approved: "You allowed it",
  denied: "You denied it",
  expired: "No answer, denied",
};
const PAGE = 50;
export const time = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });

export function ActivityView({ onError }: { onError: (message: string) => void }) {
  const [entries, setEntries] = useState<AuditEntry[] | null>(null);
  const [more, setMore] = useState(false);

  const load = useCallback(
    async (before: number | null) => {
      try {
        const page = await listAuditLog(before, PAGE);
        setEntries((current) => (before === null ? page : [...(current ?? []), ...page]));
        setMore(page.length === PAGE);
      } catch (error) {
        onError(errorMessage(error));
      }
    },
    [onError],
  );
  useEffect(() => void load(null), [load]);

  return (
    <View
      title="Activity"
      note="Every permission decision, newest first. This record cannot be edited."
      action={
        <button type="button" className="button" onClick={() => load(null)}>
          Refresh
        </button>
      }
    >
      {entries?.length === 0 && <Empty>Nothing has asked for permission yet.</Empty>}
      {entries && entries.length > 0 && (
        <ul className={LIST}>
          {entries.map((entry) => (
            <li key={entry.id} className="flex flex-wrap items-baseline gap-x-6 gap-y-1 py-3">
              <span className="min-w-0 flex-1 basis-72 font-mono text-[13px] break-words">
                {entry.action}
              </span>
              <span className="muted">
                {DECISION[entry.decision]} ·{" "}
                <time className="tabular-nums" dateTime={new Date(entry.at).toISOString()}>
                  {time.format(entry.at)}
                </time>
              </span>
            </li>
          ))}
        </ul>
      )}
      {more && entries && (
        <button
          type="button"
          className="button mt-4"
          onClick={() => load(entries[entries.length - 1].id)}
        >
          Show older
        </button>
      )}
    </View>
  );
}
