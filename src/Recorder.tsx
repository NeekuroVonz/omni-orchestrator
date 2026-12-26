import { useEffect, useRef, useState } from "react";
import * as ipc from "./ipc";

export function useRecorder(): ipc.RecorderState {
  const [state, setState] = useState<ipc.RecorderState>({ state: "idle" });
  useEffect(() => {
    const listener = ipc.onRecorderChanged(setState);
    // Listen first, so no change falls in between.
    void listener.then(ipc.recorderState).then(setState, () => {});
    return () => void listener.then((stop) => stop());
  }, []);
  return state;
}

export function duration(seconds: number) {
  const [h, m, s] = [Math.floor(seconds / 3600), Math.floor(seconds / 60) % 60, seconds % 60];
  const pad = (value: number) => String(value).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

/** After this long without a sound, say what may be wrong. */
const QUIET_MS = 10_000;
const SOURCES = [
  {
    key: "microphone",
    label: "Microphone",
    quiet: "The microphone is silent. Check that it is on, and that the system lets OmniOrchestrator use it.",
  },
  {
    key: "computer",
    label: "This computer",
    quiet:
      "This computer is silent. If people are speaking, check that the system lets OmniOrchestrator record its sound.",
  },
] as const;

type Props = {
  namespaceName: (id: number) => string;
  /** The namespace whose meeting was just turned into text. */
  saved: { name: string; masked: number } | null;
  onStop: () => void;
  onOpen: () => void;
  onDismiss: () => void;
};

/** Visible in every view while something is recorded. */
export function RecorderBar({ namespaceName, saved, onStop, onOpen, onDismiss }: Props) {
  const state = useRecorder();
  const heard = useRef([0, 0]);
  const now = Date.now();

  if (state.state === "recording") {
    state.levels.forEach((level, i) => {
      if (level > 0.0005) heard.current[i] = now;
    });
  }

  return (
    <section
      aria-label="Recorder"
      className="shrink-0 bg-neutral-50 not-empty:border-b not-empty:border-black/10 dark:bg-neutral-900 dark:not-empty:border-white/15"
    >
      {state.state === "recording" && (
        <div className="px-6 py-3">
          <div className="flex flex-wrap items-center gap-x-6 gap-y-2">
            <p className="flex items-center gap-2 font-medium">
              <span aria-hidden className="size-2.5 shrink-0 rounded-full bg-red-600 dark:bg-red-500" />
              {state.namespaceId === null
                ? "Listening"
                : `Recording in ${namespaceName(state.namespaceId)}`}
              <span className="font-normal tabular-nums">
                {duration(Math.max(0, Math.floor((now - state.startedAt) / 1000)))}
              </span>
            </p>
            <div className="flex flex-auto flex-wrap gap-x-6 gap-y-1">
              {SOURCES.map(
                ({ key, label }, i) =>
                  state.sources[key] && (
                    <span key={key} className="muted flex items-center gap-2 whitespace-nowrap">
                      {label}
                      <span
                        aria-hidden
                        className="h-1.5 w-20 overflow-hidden rounded-full bg-black/10 dark:bg-white/15"
                      >
                        <span
                          className="block h-full origin-left bg-emerald-600 transition-transform duration-200 motion-reduce:transition-none dark:bg-emerald-400"
                          style={{ transform: `scaleX(${Math.min(1, Math.sqrt(state.levels[i]))})` }}
                        />
                      </span>
                    </span>
                  ),
              )}
            </div>
            <button type="button" className="button button-primary" onClick={onStop}>
              Stop recording
            </button>
          </div>
          <div role="status">
            {SOURCES.map(
              ({ key, quiet }, i) =>
                state.sources[key] &&
                now - Math.max(state.startedAt, heard.current[i]) > QUIET_MS && (
                  <p key={key} className="muted mt-1">
                    {quiet}
                  </p>
                ),
            )}
          </div>
          {state.problem && (
            <p role="alert" className="mt-1 text-red-700 dark:text-red-400">
              {state.problem.charAt(0).toUpperCase() + state.problem.slice(1)}. What was recorded
              before this is safe.
            </p>
          )}
        </div>
      )}
      {state.state === "transcribing" && (
        <div className="flex flex-wrap items-center gap-x-6 gap-y-2 px-6 py-3">
          <p role="status" className="font-medium">
            Turning speech into text…
          </p>
          <progress
            aria-label="Turning speech into text"
            value={state.percent}
            max={100}
            className="progress min-w-20 flex-1"
          />
          <span className="muted tabular-nums">{state.percent}%</span>
          {state.namespaceId !== null && (
            <button type="button" className="button" onClick={() => void ipc.cancelTranscription()}>
              Do this later
            </button>
          )}
        </div>
      )}
      {state.state === "idle" && saved && (
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 px-6 py-3">
          <p role="status" className="min-w-0 flex-1">
            Meeting saved in {saved.name}.
            {saved.masked > 0 &&
              ` ${saved.masked} ${saved.masked === 1 ? "secret was" : "secrets were"} masked.`}
          </p>
          <button type="button" className="button" onClick={onOpen}>
            Open meetings
          </button>
          <button type="button" className="button" onClick={onDismiss}>
            Dismiss
          </button>
        </div>
      )}
    </section>
  );
}
