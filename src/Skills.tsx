import { useCallback, useEffect, useRef, useState } from "react";
import * as ipc from "./ipc";
import { FIELD } from "./Namespaces";
import { ObserverSection } from "./Observer";
import { Empty, LIST, View } from "./views";

const STATUS: Record<ipc.Skill["status"], string> = {
  draft: "Draft",
  dry_run_passed: "Ready to activate",
  active: "Active",
  retired: "Retired",
};
const DOT: Record<ipc.Skill["status"], string> = {
  draft: "border border-neutral-400",
  dry_run_passed: "bg-amber-500",
  active: "bg-emerald-600 dark:bg-emerald-400",
  retired: "bg-neutral-400",
};
const OUTCOME = { done: "Worked", would_ask: "Will ask you", failed: "Failed" };

export function SkillsView(props: {
  namespace: ipc.Namespace;
  dirs: ipc.AllowedDir[];
  observer: ipc.ObserverStatus | null;
  onObserver: () => Promise<void>;
  onError: (cause: unknown) => void;
}) {
  const { namespace, dirs, observer, onObserver, onError } = props;
  const [skills, setSkills] = useState<ipc.Skill[] | null>(null);
  const [showRetired, setShowRetired] = useState(false);
  const [opened, setOpened] = useState<number | null>(null);
  const [task, setTask] = useState("");
  const [drafting, setDrafting] = useState(false);
  const field = useRef<HTMLTextAreaElement>(null);

  const load = useCallback(
    () => ipc.listSkills(namespace.id).then(setSkills, onError),
    [namespace.id, onError],
  );
  useEffect(() => {
    void load();
    // The files may have been edited in another app.
    const refresh = () => void load();
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [load]);

  async function draft(event: React.FormEvent) {
    event.preventDefault();
    setDrafting(true);
    try {
      setOpened(await ipc.draftSkill(namespace.id, task));
      setTask("");
    } catch (cause) {
      onError(cause);
    }
    setDrafting(false);
    await load();
  }

  const retired = skills?.filter((skill) => skill.status === "retired").length ?? 0;
  const shown = skills?.filter((skill) => showRetired || skill.status !== "retired");
  return (
    <View
      title="Skills"
      note={`Playbooks agents follow in ${namespace.name}. Nothing uses a skill until you have read it and activated it.`}
    >
      {shown?.length === 0 && (
        <Empty>No skills here yet. Describe a task you repeat, and an agent drafts one.</Empty>
      )}
      {shown && shown.length > 0 && (
        <ul className={LIST}>
          {shown.map((skill) => (
            <SkillItem
              // A saved or edited file starts the form over.
              key={`${skill.id} ${skill.manifest}`}
              skill={skill}
              namespace={namespace.id}
              dirs={dirs}
              open={opened === skill.id}
              onOpen={(open) =>
                // Closing one because another opened must not close that one too.
                setOpened((now) => (open ? skill.id : now === skill.id ? null : now))
              }
              onSaved={setOpened}
              onChange={load}
              onError={onError}
            />
          ))}
        </ul>
      )}
      {retired > 0 && (
        <button
          type="button"
          className="button mt-4"
          onClick={() => setShowRetired(!showRetired)}
        >
          {showRetired ? "Hide retired" : `Show ${retired} retired`}
        </button>
      )}

      <form className="mt-8" onSubmit={draft}>
        <label htmlFor="skill-task" className="text-base font-medium">
          New skill
        </label>
        <p id="skill-task-help" className="muted mt-1 max-w-prose">
          Describe the task and how you like it done. An agent writes the draft from this text,
          which leaves this computer unless the agent runs here.
        </p>
        <textarea
          id="skill-task"
          ref={field}
          required
          rows={4}
          value={task}
          onChange={(event) => setTask(event.target.value)}
          aria-describedby="skill-task-help"
          className={`${FIELD} mt-3 py-1.5 leading-relaxed`}
        />
        <div className="mt-2 flex items-center gap-3">
          <button type="submit" className="button button-primary" disabled={drafting}>
            {drafting ? "Drafting…" : "Draft skill"}
          </button>
          {drafting && (
            <button type="button" className="button" onClick={() => void ipc.cancelDraft()}>
              Stop
            </button>
          )}
        </div>
      </form>

      <ObserverSection
        namespace={namespace}
        status={observer}
        onChange={onObserver}
        onUse={(text) => {
          setTask(text);
          field.current?.focus();
        }}
        onError={onError}
      />
    </View>
  );
}

function SkillItem(props: {
  skill: ipc.Skill;
  namespace: number;
  dirs: ipc.AllowedDir[];
  open: boolean;
  onOpen: (open: boolean) => void;
  /** Gets the ID of the version that holds the change. */
  onSaved: (id: number) => void;
  onChange: () => Promise<void>;
  onError: (cause: unknown) => void;
}) {
  const { skill, namespace, dirs, open, onOpen, onSaved, onChange, onError } = props;
  const [text, setText] = useState(skill.manifest);
  const [folder, setFolder] = useState("");
  const [report, setReport] = useState<ipc.DryRunReport | null>(null);
  const [busy, setBusy] = useState(false);
  const scripts = Object.entries(skill.scripts);
  const inUse = skill.status === "active" || skill.status === "retired";
  const title = `${skill.name}, version ${skill.version}`;
  const id = `skill-${skill.id}`;

  async function run(work: () => Promise<void>) {
    setBusy(true);
    try {
      await work();
    } catch (cause) {
      if (ipc.errorCode(cause) !== "denied") onError(cause);
    }
    setBusy(false);
    await onChange();
  }

  return (
    <li className="py-3">
      <details open={open} onToggle={(event) => onOpen(event.currentTarget.open)}>
        <summary className="cursor-pointer">
          <span className="inline-flex max-w-[calc(100%-1.5rem)] flex-wrap items-baseline gap-x-3 align-top">
            <span className="font-medium wrap-anywhere">{skill.name}</span>
            <span className="muted tabular-nums">Version {skill.version}</span>
            <span className="flex items-center gap-2">
              <span aria-hidden className={`size-2 rounded-full ${DOT[skill.status]}`} />
              {STATUS[skill.status]}
            </span>
          </span>
          <span className="muted mt-0.5 block wrap-anywhere">{skill.description}</span>
        </summary>
        <div className="mt-3">
          {skill.problem && (
            <p className="mb-3 wrap-anywhere text-red-700 dark:text-red-400">
              This version cannot be used. {ipc.errorMessage(skill.problem)}.
            </p>
          )}
          <label htmlFor={`${id}-text`} className="mb-1 block font-medium">
            SKILL.md
          </label>
          <textarea
            id={`${id}-text`}
            rows={12}
            spellCheck={false}
            value={text}
            onChange={(event) => setText(event.target.value)}
            className={`${FIELD} py-1.5 font-mono text-[13px] leading-relaxed`}
          />
          {scripts.map(([name, script]) => (
            <details key={name} className="mt-2">
              <summary className="w-fit cursor-pointer">
                Script <span className="font-mono text-[13px]">{name}</span>
              </summary>
              <pre className="mt-2 max-h-60 overflow-auto rounded-md border border-black/10 bg-neutral-50 p-3 font-mono text-[13px] dark:border-white/15 dark:bg-neutral-900">
                {script}
              </pre>
            </details>
          ))}
          <p className="muted mt-2 font-mono text-xs wrap-anywhere">{skill.path}</p>

          {skill.status === "draft" && scripts.length > 0 && text === skill.manifest && (
            <label className="mt-4 block max-w-prose">
              <span className="mb-1 block font-medium">Try its scripts on a copy of</span>
              <select
                value={folder}
                onChange={(event) => setFolder(event.target.value)}
                className={FIELD}
              >
                <option value="">An empty folder</option>
                {dirs.map(({ path }) => (
                  <option key={path} value={path}>
                    {path}
                  </option>
                ))}
              </select>
            </label>
          )}
          <div className="mt-4 flex flex-wrap gap-2">
            {text !== skill.manifest ? (
              <>
                <button
                  type="button"
                  className="button button-primary"
                  disabled={busy}
                  onClick={() =>
                    void run(async () => onSaved(await ipc.saveSkill(namespace, skill.id, text)))
                  }
                >
                  {inUse ? "Save as new draft" : "Save draft"}
                </button>
                <button type="button" className="button" onClick={() => setText(skill.manifest)}>
                  Discard changes
                </button>
              </>
            ) : (
              <>
                {skill.status === "draft" && (
                  <button
                    type="button"
                    className="button button-primary"
                    aria-label={`Dry run ${title}`}
                    disabled={busy}
                    onClick={() =>
                      void run(async () =>
                        setReport(await ipc.dryRunSkill(namespace, skill.id, folder || null)),
                      )
                    }
                  >
                    {busy ? "Trying…" : "Dry run"}
                  </button>
                )}
                {skill.status === "dry_run_passed" && (
                  <button
                    type="button"
                    className="button button-primary"
                    aria-label={`Activate ${title}`}
                    disabled={busy}
                    onClick={() => void run(() => ipc.activateSkill(namespace, skill.id))}
                  >
                    Activate…
                  </button>
                )}
                {skill.status !== "retired" && (
                  <button
                    type="button"
                    className="button"
                    aria-label={`Retire ${title}`}
                    disabled={busy}
                    onClick={() => void run(() => ipc.retireSkill(namespace, skill.id))}
                  >
                    Retire
                  </button>
                )}
              </>
            )}
          </div>
          <div role="status">
            {report && (
              <div className="mt-4">
                <p className="font-medium">
                  {report.passed
                    ? "The dry run passed."
                    : "The dry run failed. Change the skill or choose another folder, then try again."}
                </p>
                {report.steps.length > 0 && (
                  <ul className="mt-2 space-y-1">
                    {report.steps.map((step, index) => (
                      <li key={index} className="wrap-anywhere">
                        <span className={step.outcome === "failed" ? "text-red-700 dark:text-red-400" : "muted"}>
                          {OUTCOME[step.outcome]}
                        </span>{" "}
                        <span className="font-mono text-[13px]">{step.action}</span>
                        {step.detail && <span className="muted"> – {step.detail}</span>}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}
          </div>
        </div>
      </details>
    </li>
  );
}
