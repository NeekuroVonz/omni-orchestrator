import { useCallback, useEffect, useRef, useState } from "react";
import { Approval } from "./Approval";
import { Palette, type PaletteCommand } from "./Palette";
import * as ipc from "./ipc";
import { MeetingsView } from "./Meetings";
import { MemoryView } from "./Memory";
import { useModels } from "./Models";
import { NamespaceSwitcher, NewNamespace } from "./Namespaces";
import { RecorderBar } from "./Recorder";
import { RequestsView, RunView } from "./Requests";
import { SetupView } from "./Setup";
import { SkillsView } from "./Skills";
import { ToolsView } from "./Tools";
import { ActivityView, AgentsView, FoldersView, isReady } from "./views";

const VIEWS = [
  "Agents",
  "Requests",
  "Meetings",
  "Memory",
  "Skills",
  "Tools",
  "Folders",
  "Activity",
  "Setup",
] as const;
type ViewName = (typeof VIEWS)[number];

const PAGE = 50;
const LAST_NAMESPACE = "namespace";
const SET_UP = "set-up";

function apply(nodes: ipc.DagNode[], event: ipc.DagEvent): ipc.DagNode[] {
  switch (event.type) {
    case "planned":
      return event.nodes.map((node) => ({
        ...node,
        status: "pending",
        agentId: null,
        error: null,
        auditId: null,
        changes: [],
        output: null,
      }));
    case "node": {
      const { type: _, key, ...change } = event;
      return nodes.map((node) => {
        if (node.key !== key) return node;
        // Another agent may be starting over, so its predecessor's output goes.
        const again = change.status === "running" && node.status !== "awaiting_approval";
        return { ...node, ...change, output: again ? null : node.output };
      });
    }
    case "output":
      return nodes.map((node) =>
        node.key === event.key
          ? { ...node, output: node.output === null ? event.text : `${node.output}\n${event.text}` }
          : node,
      );
    case "finished":
      return nodes;
  }
}

const PALETTE_KEY = navigator.userAgent.includes("Mac") ? "⌘K" : "Ctrl K";

export default function App() {
  const [view, setView] = useState<ViewName>(() =>
    localStorage.getItem(SET_UP) ? "Agents" : "Setup",
  );
  const [agents, setAgents] = useState<ipc.AgentInfo[] | null>(null);
  const [checking, setChecking] = useState(true);
  const [dirs, setDirs] = useState<ipc.AllowedDir[]>([]);
  const [folder, setFolder] = useState<string | null>(null);
  const [namespaces, setNamespaces] = useState<ipc.Namespace[]>([]);
  const [namespaceId, setNamespaceId] = useState<number | null>(null);
  const [creating, setCreating] = useState(false);
  const [runs, setRuns] = useState<ipc.DagRun[] | null>(null);
  const [moreRuns, setMoreRuns] = useState(false);
  const [details, setDetails] = useState<Record<number, ipc.DagRunDetail>>({});
  const [masked, setMasked] = useState<Record<number, number>>({});
  const [openRun, setOpenRun] = useState<number | null>(null);
  const [approvals, setApprovals] = useState<ipc.ApprovalRequest[]>([]);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [preferred, setPreferred] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<{ id: number; name: string; masked: number } | null>(null);
  const [observer, setObserver] = useState<ipc.ObserverStatus | null>(null);
  const currentId = useRef(0);
  const main = useRef<HTMLElement>(null);
  const namespace = namespaces.find(({ id }) => id === namespaceId);

  useEffect(() => {
    // In braces because newer webviews return a promise here, and React would call it.
    main.current?.scrollTo(0, 0);
  }, [view, openRun]);

  const report = useCallback((cause: unknown) => {
    // The user stopped it, so they know.
    if (ipc.errorCode(cause) !== "cancelled") setError(ipc.errorMessage(cause));
  }, []);
  const guard = useCallback(
    async (work: () => Promise<void>) => {
      try {
        await work();
      } catch (cause) {
        report(cause);
      }
    },
    [report],
  );
  const models = useModels(report);

  const loadDirs = useCallback(async () => {
    const list = await ipc.listAllowedDirs();
    setDirs(list);
    return list;
  }, []);

  const loadObserver = useCallback(
    () => guard(async () => setObserver(await ipc.observerStatus())),
    [guard],
  );
  useEffect(() => {
    void loadObserver();
    const listener = ipc.onObserverChanged(() => void loadObserver());
    return () => void listener.then((stop) => stop());
  }, [loadObserver]);

  const checkAgents = useCallback(
    (load: () => Promise<ipc.AgentInfo[]>) => {
      setChecking(true);
      void guard(async () => setAgents(await load())).finally(() => setChecking(false));
    },
    [guard],
  );

  useEffect(() => {
    checkAgents(ipc.listAgents);
    void guard(async () => {
      const list = await loadDirs();
      setFolder((current) => current ?? list[0]?.path ?? null);
    });

    void guard(() => loadNamespaces(Number(localStorage.getItem(LAST_NAMESPACE))));

    // Listen first, then read what is already waiting, so no request falls in between.
    const add = (request: ipc.ApprovalRequest) =>
      setApprovals((current) =>
        current.some((other) => other.requestId === request.requestId)
          ? current
          : [...current, request],
      );
    const listeners = [
      ipc.onApprovalRequested(add),
      ipc.onApprovalResolved((id) =>
        setApprovals((current) => current.filter((request) => request.requestId !== id)),
      ),
      ipc.onOpenPalette(() => setPaletteOpen(true)),
    ];
    void guard(async () => {
      await Promise.all(listeners);
      (await ipc.listPendingApprovals()).forEach(add);
    });
    return () => listeners.forEach((listener) => void listener.then((stop) => stop()));
  }, [checkAgents, guard, loadDirs]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen(true);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const showDetail = useCallback((id: number, change: (detail: ipc.DagRunDetail) => ipc.DagRunDetail) => {
    setDetails((all) => (all[id] ? { ...all, [id]: change(all[id]) } : all));
  }, []);

  const loadRun = async (namespaceId: number, id: number) => {
    const detail = await ipc.getRun(namespaceId, id);
    if (!detail) return;
    setDetails((all) => {
      // The database keeps only finished replies. Keep what a stopped step had shown.
      const shown = new Map(all[id]?.nodes.map((node) => [node.key, node.output]));
      const nodes = detail.nodes.map((node) => ({
        ...node,
        output: node.output ?? shown.get(node.key) ?? null,
      }));
      return { ...all, [id]: { ...detail, nodes } };
    });
  };

  const loadRuns = useCallback(
    (namespaceId: number, before: number | null) =>
      guard(async () => {
        const page = await ipc.listRuns(namespaceId, before, PAGE);
        // The namespace may have been switched while this was loading.
        if (currentId.current !== namespaceId) return;
        setRuns((current) => (before === null ? page : [...(current ?? []), ...page]));
        setMoreRuns(page.length === PAGE);
      }),
    [guard],
  );

  function switchTo(id: number) {
    currentId.current = id;
    localStorage.setItem(LAST_NAMESPACE, String(id));
    setNamespaceId(id);
    setOpenRun(null);
    setRuns(null);
    void loadRuns(id, null);
  }

  const loadNamespaces = async (prefer: number) => {
    const list = await ipc.listNamespaces();
    setNamespaces(list);
    const next = list.find(({ id }) => id === prefer) ?? list[0];
    if (next) switchTo(next.id);
  };

  function submit(agent: ipc.AgentInfo | null, text: string, cwd: string, allowChanges: boolean) {
    if (!namespace) return;
    const home = namespace.id;
    const request = { namespaceId: home, text, cwd, agentId: agent?.id ?? null, allowChanges };
    // Events can arrive before the run has an ID here, so each one waits for `started`.
    const started = ipc
      .submitRequest(request, (event) => {
        void started.then((id) => {
          if (id === null) return;
          if (event.type === "finished") {
            void guard(() => loadRun(home, id));
            void loadRuns(currentId.current, null);
          } else {
            showDetail(id, (detail) => ({ ...detail, nodes: apply(detail.nodes, event) }));
          }
        });
      })
      .then(async ({ runId, masked }) => {
        await loadRun(home, runId);
        setMasked((all) => ({ ...all, [runId]: masked }));
        if (currentId.current === home) {
          setView("Requests");
          setOpenRun(runId);
          void loadRuns(home, null);
        }
        return runId;
      })
      .catch((cause) => {
        setError(ipc.errorMessage(cause));
        return null;
      });
  }

  function open(run: ipc.DagRun) {
    setOpenRun(run.id);
    // A run in progress is already up to date here, and the database has no partial output.
    if (details[run.id]?.run.status !== "running") void guard(() => loadRun(currentId.current, run.id));
  }

  const answer = (request: ipc.ApprovalRequest, approved: boolean) => {
    setApprovals((current) => current.filter((other) => other.requestId !== request.requestId));
    void guard(() => ipc.resolveApproval(request.requestId, approved));
  };

  const undo = async (id: number, auditId: number) => {
    let undone = false;
    await guard(async () => {
      await ipc.rollback(auditId);
      undone = true;
    });
    // Even a failed undo may have restored some of the files.
    await guard(() => loadRun(currentId.current, id));
    return undone;
  };

  /** `work` turns a meeting in the namespace `id` into text. */
  const saveMeeting = (id: number, work: () => Promise<ipc.Transcribed>) =>
    guard(async () => {
      setSaved(null);
      const { masked } = await work();
      setSaved({ id, name: namespaceName(id), masked });
    });
  const namespaceName = (id: number) => namespaces.find((other) => other.id === id)?.name ?? "";
  const stopRecording = () =>
    guard(async () => {
      const now = await ipc.recorderState();
      if (now.state !== "recording") return;
      // A spoken request that was cut off, by a reload for example. Its text has no place to go.
      if (now.namespaceId === null) await ipc.stopVoice();
      else await saveMeeting(now.namespaceId, ipc.stopRecording);
    });

  const addFolder = (access: ipc.AllowedDir["access"]) =>
    guard(async () => {
      const dir = await ipc.addAllowedDir(access);
      if (!dir) return;
      await loadDirs();
      setFolder((current) => current ?? dir.path);
    });

  const removeFolder = (path: string) =>
    guard(async () => {
      await ipc.removeAllowedDir(path);
      const list = await loadDirs();
      setFolder((current) => (current === path ? (list[0]?.path ?? null) : current));
    });

  const commands: PaletteCommand[] = [
    ...VIEWS.map((name) => ({ id: name, label: `Go to ${name}`, run: () => setView(name) })),
    { id: "check", label: "Check agents again", run: () => checkAgents(ipc.refreshAgents) },
    { id: "add-folder", label: "Add folder", run: () => void addFolder("read") },
    { id: "new-namespace", label: "New namespace", run: () => setCreating(true) },
    ...namespaces
      .filter(({ id }) => id !== namespaceId)
      .map(({ id, name }) => ({
        id: `namespace-${id}`,
        label: `Switch to ${name}`,
        run: () => switchTo(id),
      })),
  ];

  const approval = approvals[0];
  const detail = openRun === null ? undefined : details[openRun];

  return (
    <div className="flex h-dvh flex-col md:flex-row">
      <nav
        aria-label="Main"
        className="flex shrink-0 flex-wrap items-end gap-1 border-b border-black/10 bg-neutral-50 p-3 md:w-52 md:flex-col md:flex-nowrap md:items-stretch md:border-r md:border-b-0 dark:border-white/15 dark:bg-neutral-900"
      >
        <NamespaceSwitcher
          namespaces={namespaces}
          current={namespace}
          onSwitch={switchTo}
          onNew={() => setCreating(true)}
        />
        <button
          type="button"
          className="button flex-1 basis-32 justify-between md:mb-3 md:flex-none"
          onClick={() => setPaletteOpen(true)}
        >
          New request
          <kbd className="muted font-sans text-xs font-normal">{PALETTE_KEY}</kbd>
        </button>
        {VIEWS.map((name) => (
          <button
            key={name}
            type="button"
            aria-current={view === name ? "page" : undefined}
            onClick={() => {
              setView(name);
              setOpenRun(null);
            }}
            className="min-h-8 cursor-pointer rounded-md px-3 py-1 text-left hover:bg-black/5 aria-[current]:bg-black/10 aria-[current]:font-medium dark:hover:bg-white/10 dark:aria-[current]:bg-white/15"
          >
            {name}
          </button>
        ))}
        {observer?.running && (
          <button
            type="button"
            className="muted flex min-h-8 cursor-pointer items-center gap-2 rounded-md px-3 py-1 text-left hover:bg-black/5 md:mt-auto dark:hover:bg-white/10"
            onClick={() => {
              if (observer.namespaceId && observer.namespaceId !== namespaceId)
                switchTo(observer.namespaceId);
              setView("Skills");
            }}
          >
            <span aria-hidden className="size-2 shrink-0 rounded-full bg-red-600 dark:bg-red-400" />
            Observing {observer.apps.length === 1 ? "1 app" : `${observer.apps.length} apps`}
          </button>
        )}
      </nav>

      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <RecorderBar
          namespaceName={namespaceName}
          saved={saved}
          onStop={() => void stopRecording()}
          onOpen={() => {
            if (saved && saved.id !== namespaceId) switchTo(saved.id);
            setView("Meetings");
            setSaved(null);
          }}
          onDismiss={() => setSaved(null)}
        />
        <main ref={main} className="min-w-0 flex-1 overflow-y-auto">
          {error && (
            <div
              role="alert"
              className="flex items-center justify-between gap-4 border-b border-red-700/30 bg-red-50 px-6 py-3 text-red-900 dark:bg-red-950 dark:text-red-100"
            >
              <span className="min-w-0 break-words">{error}</span>
              <button type="button" className="button" onClick={() => setError(null)}>
                Dismiss
              </button>
            </div>
          )}
          {view === "Agents" && (
            <AgentsView
              agents={agents}
              checking={checking}
              onCheck={() => checkAgents(ipc.refreshAgents)}
              onAsk={(agent) => {
                setPreferred(agent.id);
                setPaletteOpen(true);
              }}
            />
          )}
          {view === "Requests" && namespace && !detail && (
            <RequestsView
              namespace={namespace.name}
              runs={runs}
              more={moreRuns}
              onMore={() => runs && void loadRuns(namespace.id, runs[runs.length - 1].id)}
              onNew={() => setPaletteOpen(true)}
              onOpen={open}
            />
          )}
          {view === "Requests" && detail && (
            <RunView
              key={detail.run.id}
              detail={detail}
              masked={masked[detail.run.id] ?? 0}
              agentName={(id) => agents?.find((agent) => agent.id === id)?.name ?? id}
              onBack={() => setOpenRun(null)}
              onStop={() => void guard(() => ipc.cancelRun(detail.run.id))}
              onUndo={(auditId) => undo(detail.run.id, auditId)}
            />
          )}
          {view === "Meetings" && namespace && (
            <MeetingsView
              key={namespace.id}
              namespace={namespace}
              models={models}
              onStart={(sources) =>
                void guard(async () => {
                  setSaved(null);
                  await ipc.startRecording(namespace.id, sources);
                })
              }
              onTranscribe={(id) =>
                void saveMeeting(namespace.id, () => ipc.transcribeRecording(namespace.id, id))
              }
              onOpenMemory={() => setView("Memory")}
              onError={report}
            />
          )}
          {view === "Memory" && namespace && (
            <MemoryView
              key={namespace.id}
              namespace={namespace}
              agents={agents ?? []}
              models={models}
              onError={report}
              onDelete={() =>
                void guard(async () => {
                  await ipc.deleteNamespace(namespace.id);
                  void loadObserver();
                  await loadNamespaces(0);
                })
              }
            />
          )}
          {view === "Skills" && namespace && (
            <SkillsView
              key={namespace.id}
              namespace={namespace}
              dirs={dirs}
              observer={observer}
              onObserver={loadObserver}
              onError={report}
            />
          )}
          {view === "Tools" && <ToolsView onError={report} />}
          {view === "Setup" && (
            <SetupView
              ready={agents?.filter(isReady).length ?? null}
              folders={dirs.length}
              models={models}
              onOpen={setView}
              onDone={
                localStorage.getItem(SET_UP)
                  ? null
                  : () => {
                      localStorage.setItem(SET_UP, "1");
                      setView("Agents");
                    }
              }
              onError={report}
            />
          )}
          {view === "Folders" && (
            <FoldersView
              dirs={dirs}
              agents={agents ?? []}
              onAdd={addFolder}
              onRemove={removeFolder}
              onError={setError}
            />
          )}
          {view === "Activity" && <ActivityView onError={setError} />}
        </main>
      </div>

      {paletteOpen && (
        <Palette
          agents={(agents ?? []).filter(isReady)}
          preferred={preferred}
          dirs={dirs}
          commands={commands}
          folder={folder}
          onFolder={setFolder}
          onPickFolder={() =>
            void guard(async () => {
              const path = await ipc.pickFolder();
              if (path) setFolder(path);
            })
          }
          onAsk={submit}
          onClose={() => {
            setPaletteOpen(false);
            setPreferred(null);
          }}
        />
      )}
      {creating && (
        <NewNamespace
          onCreated={(created) => {
            setCreating(false);
            void guard(() => loadNamespaces(created.id));
          }}
          onClose={() => setCreating(false)}
        />
      )}
      {approval && (
        <Approval
          key={approval.requestId}
          request={approval}
          waiting={approvals.length - 1}
          onAnswer={(approved) => answer(approval, approved)}
        />
      )}
    </div>
  );
}
