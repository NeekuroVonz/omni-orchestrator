import { useCallback, useEffect, useState } from "react";
import * as ipc from "./ipc";
import { LIST } from "./views";

const USE: Record<ipc.ModelInfo["id"], string> = {
  "speech-large": "Best for meetings. Hears most accurately.",
  "speech-small": "Best for spoken requests. Answers sooner but makes more mistakes.",
  search: "Finds memory by meaning, even when the words or the language differ.",
};

/** Kept in the app, so a download goes on when the user opens another view. */
export function useModels(onError: (cause: unknown) => void) {
  const [models, setModels] = useState<ipc.ModelInfo[]>([]);
  const [download, setDownload] = useState<{ id: string; done: number } | null>(null);

  const load = useCallback(() => ipc.listModels().then(setModels, onError), [onError]);
  useEffect(() => void load(), [load]);

  async function start(id: string) {
    setDownload({ id, done: 0 });
    try {
      await ipc.downloadModel(id, (done) => setDownload((now) => now && { id, done }));
    } catch (cause) {
      onError(cause);
    }
    setDownload(null);
    await load();
  }
  return { models, download, start, stop: () => void ipc.cancelDownload() };
}

export type Models = ReturnType<typeof useModels>;

export const hasSpeech = ({ models }: Models) =>
  models.some((model) => model.id !== "search" && model.ready);

const megabytes = (bytes: number) => Math.round(bytes / 1e6);

export function ModelList({ models: state, only }: { models: Models; only: ipc.ModelInfo["id"][] }) {
  const { models, download, start, stop } = state;
  return (
    <ul className={LIST}>
      {models
        .filter((model) => only.includes(model.id))
        .map((model) => {
          const done = download?.id === model.id ? download.done : null;
          return (
            <li key={model.id} className="flex flex-wrap items-center gap-x-6 gap-y-2 py-3">
              <div className="min-w-0 flex-1 basis-60">
                <h3 className="font-medium">
                  {model.name}
                  <span className="muted ml-2 font-normal tabular-nums">
                    {megabytes(model.bytes)} MB
                  </span>
                </h3>
                <p className="muted mt-0.5">{USE[model.id]}</p>
                {done !== null && (
                  <p className="mt-2 flex items-center gap-3">
                    <progress
                      aria-label={`Downloading ${model.name}`}
                      value={done}
                      max={model.bytes}
                      className="progress min-w-0 flex-1"
                    />
                    <span className="muted tabular-nums">{megabytes(done)} MB</span>
                  </p>
                )}
              </div>
              {model.ready ? (
                <span className="flex items-center gap-2">
                  <span aria-hidden className="size-2 rounded-full bg-emerald-600 dark:bg-emerald-400" />
                  Ready
                </span>
              ) : done !== null ? (
                <button
                  type="button"
                  className="button"
                  aria-label={`Stop downloading ${model.name}`}
                  onClick={stop}
                >
                  Stop
                </button>
              ) : (
                <button
                  type="button"
                  className="button"
                  aria-label={`Download ${model.name}`}
                  disabled={download !== null}
                  onClick={() => void start(model.id)}
                >
                  Download
                </button>
              )}
            </li>
          );
        })}
    </ul>
  );
}
