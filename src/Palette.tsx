import { useEffect, useRef, useState } from "react";
import {
  errorCode,
  errorMessage,
  startVoice,
  stopVoice,
  type AgentInfo,
  type AllowedDir,
} from "./ipc";

export type PaletteCommand = { id: string; label: string; run: () => void };

type Props = {
  agents: AgentInfo[];
  /** Listed first, when an agent was picked before opening. */
  preferred: string | null;
  dirs: AllowedDir[];
  commands: PaletteCommand[];
  folder: string | null;
  onFolder: (path: string) => void;
  onPickFolder: () => void;
  /** Without an agent, the request is split into steps. */
  onAsk: (agent: AgentInfo | null, prompt: string, folder: string, allowChanges: boolean) => void;
  onClose: () => void;
};

const OTHER = "\0other";

export function Palette(props: Props) {
  const { agents, preferred, dirs, commands, folder, onFolder, onPickFolder, onAsk, onClose } =
    props;
  const dialog = useRef<HTMLDialogElement>(null);
  const [text, setText] = useState("");
  const [selected, setSelected] = useState(0);
  const [allowChanges, setAllowChanges] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const voice = useVoice((spoken) => {
    setText((typed) => (typed.trim() ? `${typed.trimEnd()} ${spoken}` : spoken));
    setSelected(0);
    input.current?.focus();
  });

  useEffect(() => dialog.current?.showModal(), []);

  const prompt = text.trim();
  const matching = commands.filter((command) =>
    command.label.toLowerCase().includes(prompt.toLowerCase()),
  );
  const access = dirs.find((dir) => dir.path === folder)?.access;
  const ask = (agent: AgentInfo | null) => ({
    id: agent ? `ask-${agent.id}` : "plan",
    label: agent ? `Ask ${agent.name}` : "Split into steps and run",
    disabled: folder === null,
    run: () =>
      folder !== null && onAsk(agent, prompt, folder, allowChanges && access === "write"),
  });
  const asks =
    prompt && agents.length > 0
      ? [ask(null), ...agents.map(ask)].sort(
          (a, b) => Number(b.id === `ask-${preferred}`) - Number(a.id === `ask-${preferred}`),
        )
      : [];
  const options = [...asks, ...matching.map((command) => ({ ...command, disabled: false }))];
  const active = Math.min(selected, options.length - 1);

  function choose(index: number) {
    const option = options[index];
    if (!option || option.disabled) return;
    onClose();
    option.run();
  }

  function onKeyDown(event: React.KeyboardEvent) {
    // Enter also confirms text in an input method, such as Vietnamese or Japanese.
    if (event.nativeEvent.isComposing || options.length === 0) return;
    if (event.key === "ArrowDown") setSelected((active + 1) % options.length);
    else if (event.key === "ArrowUp") setSelected((active - 1 + options.length) % options.length);
    else if (event.key === "Enter") choose(active);
    else return;
    event.preventDefault();
  }

  const folders = dirs.map((dir) => dir.path);
  if (folder !== null && !folders.includes(folder)) folders.push(folder);

  return (
    <dialog
      ref={dialog}
      aria-label="Command palette"
      onClose={onClose}
      onClick={(event) => event.target === dialog.current && onClose()}
      className="mx-auto mt-[12vh] w-[min(40rem,calc(100vw-2rem))] overflow-hidden rounded-xl border border-black/15 bg-white p-0 text-inherit shadow-xl backdrop:bg-black/40 dark:border-white/20 dark:bg-neutral-900"
    >
      <div className="flex items-center gap-2 pr-3">
        <input
          ref={input}
          autoFocus
          role="combobox"
          aria-label="Request or command"
          aria-expanded={options.length > 0}
          aria-controls="palette-options"
          aria-activedescendant={options[active] ? `option-${options[active].id}` : undefined}
          placeholder="Ask an agent, or find a command"
          value={text}
          onChange={(event) => {
            setText(event.target.value);
            setSelected(0);
          }}
          onKeyDown={onKeyDown}
          className="min-w-0 flex-1 bg-transparent px-4 py-4 text-base outline-none placeholder:text-neutral-500 dark:placeholder:text-neutral-400"
        />
        <button
          type="button"
          className="button touch-none select-none"
          aria-pressed={voice.state === "listening"}
          disabled={voice.state === "writing"}
          onPointerDown={(event) => {
            if (event.button !== 0) return;
            event.currentTarget.setPointerCapture(event.pointerId);
            voice.press();
          }}
          onLostPointerCapture={voice.release}
          onKeyDown={(event) => {
            if (event.key !== " " && event.key !== "Enter") return;
            event.preventDefault();
            if (!event.repeat) voice.press();
          }}
          onKeyUp={(event) => {
            if (event.key === " " || event.key === "Enter") voice.release();
          }}
          // A system question about the microphone takes the focus and hides the release.
          onBlur={voice.release}
        >
          {voice.state === "listening" && (
            <span aria-hidden className="size-2.5 shrink-0 rounded-full bg-red-600 dark:bg-red-500" />
          )}
          {voice.state === "listening"
            ? "Release to finish"
            : voice.state === "writing"
              ? "Writing…"
              : "Hold to talk"}
        </button>
      </div>
      <p role="status" className="px-4 pb-3 empty:hidden">
        {voice.problem}
      </p>

      <ul
        id="palette-options"
        role="listbox"
        aria-label="Results"
        className="max-h-[40vh] overflow-y-auto border-y border-black/10 p-2 dark:border-white/15"
      >
        {options.map((option, index) => (
          <li
            key={option.id}
            id={`option-${option.id}`}
            role="option"
            aria-selected={index === active}
            aria-disabled={option.disabled}
            onMouseMove={() => setSelected(index)}
            onClick={() => choose(index)}
            className="cursor-pointer rounded-md px-3 py-2 aria-disabled:cursor-default aria-disabled:opacity-50 aria-selected:bg-black/5 dark:aria-selected:bg-white/10"
          >
            {option.label}
          </li>
        ))}
        {options.length === 0 && (
          <li className="muted px-3 py-2">
            No agent is ready. Open Agents to see what each one needs.
          </li>
        )}
      </ul>

      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-3">
        <label htmlFor="palette-folder" className="muted">
          Folder
        </label>
        <select
          id="palette-folder"
          value={folder ?? ""}
          onChange={(event) =>
            event.target.value === OTHER ? onPickFolder() : onFolder(event.target.value)
          }
          className="min-h-8 max-w-full min-w-0 flex-1 rounded-md border border-black/15 bg-white px-2 dark:border-white/20 dark:bg-neutral-900"
        >
          {folder === null && (
            <option value="" disabled>
              Choose a folder first
            </option>
          )}
          {folders.map((path) => (
            <option key={path} value={path}>
              {path}
            </option>
          ))}
          <option value={OTHER}>Other folder…</option>
        </select>
        {access === "write" && (
          <label className="flex w-full cursor-pointer items-center gap-2 py-1">
            <input
              type="checkbox"
              checked={allowChanges}
              onChange={(event) => setAllowChanges(event.target.checked)}
              className="size-4"
            />
            Let agents change files for this request
          </label>
        )}
        <p className="muted w-full" role="status">
          {folder === null
            ? "Agents work inside one folder."
            : access === undefined
              ? "You will be asked to approve each step in this folder."
              : access === "write" && allowChanges
                ? "You can undo what agents change in this folder."
                : "Agents can read this folder but not change it."}
        </p>
      </div>
    </dialog>
  );
}

/** Records while the button is held, then passes on what was said. */
function useVoice(onText: (text: string) => void) {
  const [state, setState] = useState<"idle" | "listening" | "writing">("idle");
  const [problem, setProblem] = useState<string | null>(null);
  /** Set from the press until the release, so each press is stopped exactly once. */
  const started = useRef<Promise<void> | null>(null);
  const open = useRef(true);

  function press() {
    if (started.current || state !== "idle") return;
    setProblem(null);
    setState("listening");
    started.current = startVoice();
    // Reported on release. This only keeps the browser from calling it unhandled.
    started.current.catch(() => {});
  }

  async function release() {
    const starting = started.current;
    if (!starting) return;
    started.current = null;
    setState("writing");
    try {
      // The recorder may still be opening the microphone.
      await starting;
      const text = await stopVoice();
      if (open.current) onText(text);
    } catch (cause) {
      setProblem(
        errorCode(cause) === "no_speech"
          ? "No speech was heard. Hold the button while you talk."
          : `${errorMessage(cause)}.`,
      );
    }
    setState("idle");
  }

  const latest = useRef(release);
  latest.current = release;
  useEffect(() => {
    open.current = true;
    return () => {
      open.current = false;
      void latest.current();
    };
  }, []);

  return { state, problem, press, release: () => void release() };
}
