import { useCallback, useEffect, useState } from "react";
import * as ipc from "./ipc";
import { Empty, LIST } from "./views";

const KIND: Record<ipc.Observed["patterns"][number]["steps"][number]["kind"], string> = {
  text: "a text field",
  button: "a button",
  choice: "a choice",
  list: "a list or table",
  menu: "a menu",
  other: "something else",
};
const sentence = (steps: ipc.Observed["patterns"][number]["steps"]) =>
  steps.map(({ app, kind }) => `${app} (${KIND[kind]})`);

export function ObserverSection(props: {
  namespace: ipc.Namespace;
  status: ipc.ObserverStatus | null;
  onChange: () => Promise<void>;
  /** Starts a new skill from this text. */
  onUse: (text: string) => void;
  onError: (cause: unknown) => void;
}) {
  const { namespace, status, onChange, onUse, onError } = props;
  const here = status?.namespaceId === namespace.id;
  const [running, setRunning] = useState<ipc.ObservedApp[]>([]);
  const [chosen, setChosen] = useState<ipc.ObservedApp[] | null>(null);
  const [observed, setObserved] = useState<ipc.Observed | null>(null);
  const [blocked, setBlocked] = useState(false);

  const load = useCallback(async () => {
    try {
      const [apps, seen] = await Promise.all([
        ipc.listRunningApps(),
        ipc.listPatterns(namespace.id),
      ]);
      setRunning(apps);
      setObserved(seen);
    } catch (cause) {
      onError(cause);
    }
  }, [namespace.id, onError]);
  useEffect(() => void load(), [load]);

  const on = here && status.running;
  const picked = chosen ?? (here ? status.apps : []);
  const isPicked = (app: ipc.ObservedApp) => picked.some((other) => other.id === app.id);
  // Apps chosen earlier may be closed now.
  const options = [...picked, ...running.filter((app) => !isPicked(app))].sort((a, b) =>
    a.name.localeCompare(b.name),
  );

  async function turn(enabled: boolean) {
    setBlocked(false);
    try {
      await ipc.setObserver(namespace.id, enabled, picked);
      setChosen(null);
    } catch (cause) {
      if (ipc.errorCode(cause) === "not_permitted") setBlocked(true);
      else onError(cause);
    }
    await onChange();
    await load();
  }

  const needsPermission = blocked || (here && status.enabled && !status.running);
  return (
    <section className="mt-12">
      <h2 className="text-base font-medium">Workflow observer</h2>
      <p className="muted mt-1 max-w-prose">
        Looks for steps you repeat in the apps you tick, and suggests a skill for them. It notes
        which app is in use and what kind of control, such as a text field. It never reads what you
        type, titles or contents. Notes stay on this computer and are deleted after 30 days.
      </p>
      {status && !here && status.running && (
        <p className="mt-2">It is on in another namespace. Turning it on here stops it there.</p>
      )}
      <fieldset disabled={on} className="mt-4">
        <legend className="mb-1 font-medium">Apps to observe</legend>
        <ul className="grid gap-x-6 sm:grid-cols-2">
          {options.map((app) => (
            <li key={app.id}>
              <label className="flex min-h-8 min-w-0 items-center gap-2">
                <input
                  type="checkbox"
                  className="size-4 shrink-0"
                  checked={isPicked(app)}
                  onChange={(event) =>
                    setChosen(
                      event.target.checked
                        ? [...picked, app]
                        : picked.filter((other) => other.id !== app.id),
                    )
                  }
                />
                <span className="min-w-0 wrap-anywhere">{app.name}</span>
              </label>
            </li>
          ))}
        </ul>
        {options.length === 0 && <p className="muted">Open an app to see it here.</p>}
      </fieldset>
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <button
          type="button"
          className="button"
          disabled={!on && picked.length === 0}
          onClick={() => void turn(!on)}
        >
          {on ? "Stop observing" : "Start observing"}
        </button>
        <button type="button" className="button" onClick={() => void load()}>
          Refresh
        </button>
      </div>
      <div role="status">
        {needsPermission && (
          <p className="mt-3 flex flex-wrap items-center gap-3">
            Your system has to allow this. Answer its question or open its settings, then start
            again. Allow only the apps you ticked. The observer never needs control of all apps.
            <button
              type="button"
              className="button"
              onClick={() => void ipc.requestPermission("accessibility").catch(onError)}
            >
              Open settings
            </button>
          </p>
        )}
      </div>

      {observed && observed.steps > 0 && (
        <div className="mt-6">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-x-6 gap-y-2">
            <h3 className="font-medium">
              Repeated steps
              <span className="muted ml-2 font-normal tabular-nums">
                {observed.steps === 1 ? "1 note" : `${observed.steps} notes`}
              </span>
            </h3>
            <button
              type="button"
              className="button"
              onClick={() =>
                void ipc.forgetObservations(namespace.id).then(load, (cause) => {
                  if (ipc.errorCode(cause) !== "denied") onError(cause);
                })
              }
            >
              Delete all notes
            </button>
          </div>
          {observed.patterns.length === 0 ? (
            <Empty>Nothing has repeated three times yet.</Empty>
          ) : (
            <ul className={LIST}>
              {observed.patterns.map((pattern) => {
                const steps = sentence(pattern.steps);
                return (
                  <li
                    key={steps.join()}
                    className="flex flex-wrap items-start justify-between gap-x-6 gap-y-2 py-3"
                  >
                    <p className="min-w-0 flex-1 basis-60 wrap-anywhere">
                      {steps.join(", then ")}
                      <span className="muted"> · {pattern.times} times</span>
                    </p>
                    <button
                      type="button"
                      className="button"
                      aria-label={`Use for a skill: ${steps.join(", then ")}`}
                      onClick={() =>
                        onUse(
                          `I often do these steps, in this order:\n${steps
                            .map((step, index) => `${index + 1}. ${step}`)
                            .join("\n")}\n\nWhat I am doing: `,
                        )
                      }
                    >
                      Use for a skill
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}
    </section>
  );
}
