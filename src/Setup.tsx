import { useCallback, useEffect, useState, type ReactNode } from "react";
import * as ipc from "./ipc";
import { hasSpeech, type Models } from "./Models";
import { LIST, View } from "./views";

const STATE: Record<ipc.Permission, string> = {
  granted: "Allowed",
  denied: "Not allowed",
  not_asked: "Not asked yet",
  unknown: "Asked on first use",
  not_needed: "Not needed",
};

const PERMISSIONS: { kind: ipc.PermissionKind; name: string; why: string }[] = [
  {
    kind: "microphone",
    name: "Microphone",
    why: "To record meetings and spoken requests. It is on only while the recording bar shows.",
  },
  {
    kind: "computerSound",
    name: "Computer sound",
    why: "To hear the other people in an online meeting. Only sound is recorded, not the screen.",
  },
  {
    kind: "accessibility",
    name: "Accessibility",
    why: "Only for the workflow observer, which is off until you turn it on. Newer versions of macOS call it System & App Protection Override. Allow only the apps you want observed, not all apps.",
  },
];

export function SetupView(props: {
  /** Agents that are ready, once known. */
  ready: number | null;
  folders: number;
  models: Models;
  onOpen: (view: "Agents" | "Folders" | "Meetings") => void;
  /** Set until the first setup is finished. */
  onDone: (() => void) | null;
  onError: (cause: unknown) => void;
}) {
  const { ready, folders, models, onOpen, onDone, onError } = props;
  const [permissions, setPermissions] = useState<ipc.Permissions | null>(null);

  const load = useCallback(
    () => ipc.listPermissions().then(setPermissions, onError),
    [onError],
  );
  useEffect(() => {
    void load();
    // The user comes back here from the system's settings.
    const refresh = () => void load();
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [load]);

  const open = (view: "Agents" | "Folders" | "Meetings", name: string) => (
    <button
      type="button"
      className="button"
      aria-label={`Open ${view} to set up ${name.toLowerCase()}`}
      onClick={() => onOpen(view)}
    >
      Open {view}
    </button>
  );

  return (
    <View
      title={onDone ? "Welcome to OmniOrchestrator" : "Setup"}
      note="Everything here is optional except one agent. You can come back at any time."
      action={
        onDone && (
          <button type="button" className="button button-primary" onClick={onDone}>
            Start using the app
          </button>
        )
      }
    >
      <h2 className="mb-3 text-base font-medium">The basics</h2>
      <ul className={LIST}>
        <Item
          name="Agents"
          why="The AI tools that do the work, each with its own sign-in. At least one must be ready."
          state={ready === null ? "Checking…" : `${ready} ready`}
          done={ready !== null && ready > 0}
          action={open("Agents", "Agents")}
        />
        <Item
          name="Folders"
          why="Where agents may read without asking you each time."
          state={folders === 1 ? "1 folder" : `${folders} folders`}
          done={folders > 0}
          action={open("Folders", "Folders")}
        />
        <Item
          name="Speech to text"
          why="Turns recordings into text on this computer. It needs one download."
          state={hasSpeech(models) ? "Ready" : "Not downloaded"}
          done={hasSpeech(models)}
          action={open("Meetings", "Speech to text")}
        />
      </ul>
      <h2 className="mt-10 text-base font-medium">Permissions of this computer</h2>
      <p className="muted mt-1 mb-3 max-w-prose">
        Your system asks you before a feature uses these for the first time. You can also answer
        now. The rest of the app works without them.
      </p>
      <ul className={LIST}>
        {permissions &&
          PERMISSIONS.map(({ kind, name, why }) => {
            const now = permissions[kind];
            return (
              <Item
                key={kind}
                name={name}
                why={why}
                state={STATE[now]}
                done={now === "granted" || now === "not_needed"}
                action={
                  now !== "not_needed" && (
                    <button
                      type="button"
                      className="button"
                      aria-label={
                        now === "not_asked" ? `Allow ${name}` : `Open system settings for ${name}`
                      }
                      onClick={() => void ipc.requestPermission(kind).then(load, onError)}
                    >
                      {now === "not_asked" ? "Allow…" : "Open settings"}
                    </button>
                  )
                }
              />
            );
          })}
      </ul>
    </View>
  );
}

function Item(props: { name: string; why: string; state: string; done: boolean; action: ReactNode }) {
  const { name, why, state, done, action } = props;
  return (
    <li className="flex flex-wrap items-center gap-x-6 gap-y-2 py-4">
      <div className="min-w-0 flex-1 basis-60">
        <h3 className="font-medium">{name}</h3>
        <p className="muted mt-0.5">{why}</p>
        <p className="mt-1 flex items-center gap-2">
          <span
            aria-hidden
            className={`size-2 rounded-full ${
              done ? "bg-emerald-600 dark:bg-emerald-400" : "border border-neutral-400"
            }`}
          />
          {state}
        </p>
      </div>
      {action}
    </li>
  );
}
