import { useCallback, useEffect, useState } from "react";
import * as ipc from "./ipc";
import { hasSpeech, ModelList, type Models } from "./Models";
import { duration, useRecorder } from "./Recorder";
import { Empty, LIST, time, View } from "./views";

const PAGE = 20;
const SPEECH: ipc.ModelInfo["id"][] = ["speech-large", "speech-small"];

type Props = {
  namespace: ipc.Namespace;
  models: Models;
  onStart: (sources: ipc.AudioSources) => void;
  onTranscribe: (recordingId: number) => void;
  onOpenMemory: () => void;
  onError: (cause: unknown) => void;
};

export function MeetingsView(props: Props) {
  const { namespace, models, onStart, onTranscribe, onOpenMemory, onError } = props;
  const recorder = useRecorder().state;
  const [sources, setSources] = useState<ipc.AudioSources>({ microphone: true, computer: true });
  const [meetings, setMeetings] = useState<ipc.Meeting[] | null>(null);
  const [more, setMore] = useState(false);
  const [left, setLeft] = useState<ipc.LeftRecording[]>([]);
  const [agentId, setAgentId] = useState<string | null>(null);

  const load = useCallback(
    async (before: number | null) => {
      try {
        const [page, recordings, status] = await Promise.all([
          ipc.listMeetings(namespace.id, before, PAGE),
          ipc.listRecordings(namespace.id),
          ipc.memoryStatus(namespace.id),
        ]);
        setMeetings((current) => (before === null ? page : [...(current ?? []), ...page]));
        setMore(page.length === PAGE);
        setLeft(recordings);
        setAgentId(status.agentId);
      } catch (cause) {
        onError(cause);
      }
    },
    [namespace.id, onError],
  );

  // Again when a recording ends, and when facts have been taken from a meeting.
  useEffect(() => void load(null), [load, recorder]);
  useEffect(() => {
    const listener = ipc.onMemoryChanged(() => void load(null));
    return () => void listener.then((stop) => stop());
  }, [load]);

  const remove = (work: Promise<void>) => void work.then(() => load(null), onError);
  const ready = hasSpeech(models);

  return (
    <View
      title="Meetings"
      note={`Meetings recorded in ${namespace.name}. Speech becomes text on this computer, then the audio is deleted.`}
      action={
        <button
          type="button"
          className="button button-primary"
          disabled={!ready || recorder !== "idle" || !(sources.microphone || sources.computer)}
          onClick={() => onStart(sources)}
        >
          Start recording
        </button>
      }
    >
      <fieldset>
        <legend className="font-medium">Record</legend>
        <div className="mt-2 flex flex-wrap gap-x-6 gap-y-1">
          {(
            [
              ["microphone", "Microphone"],
              ["computer", "Sound from this computer"],
            ] as const
          ).map(([key, label]) => (
            <label key={key} className="flex min-h-8 cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                className="size-4"
                checked={sources[key]}
                onChange={(event) => setSources({ ...sources, [key]: event.target.checked })}
              />
              {label}
            </label>
          ))}
        </div>
        <p className="muted mt-1 max-w-prose">
          Get everyone’s consent before you record. Headphones keep other voices from being heard
          twice.
        </p>
      </fieldset>

      {ready ? (
        <details className="mt-4">
          <summary className="cursor-pointer">Speech models</summary>
          <div className="mt-2">
            <ModelList models={models} only={SPEECH} />
          </div>
        </details>
      ) : (
        <section className="mt-6">
          <h2 className="font-medium">Download a speech model first</h2>
          <p className="muted mt-1 mb-3 max-w-prose">
            One is enough. Both understand English, Vietnamese and many other languages, and work
            without the internet once downloaded from Hugging Face.
          </p>
          <ModelList models={models} only={SPEECH} />
        </section>
      )}

      {left.length > 0 && (
        <section className="mt-8">
          <h2 className="font-medium">Not turned into text yet</h2>
          <ul className={`mt-2 ${LIST}`}>
            {left.map((recording) => (
              <li key={recording.id} className="flex flex-wrap items-center gap-x-6 gap-y-2 py-3">
                <p className="min-w-0 flex-1 basis-60 tabular-nums">
                  {time.format(recording.id)}
                  <span className="muted ml-2">{duration(recording.seconds)}</span>
                </p>
                <div className="flex gap-2">
                  <button
                    type="button"
                    className="button"
                    disabled={!ready || recorder !== "idle"}
                    onClick={() => onTranscribe(recording.id)}
                  >
                    Turn into text
                  </button>
                  <button
                    type="button"
                    className="button"
                    aria-label={`Delete the recording of ${time.format(recording.id)}`}
                    disabled={recorder !== "idle"}
                    onClick={() => remove(ipc.deleteRecording(namespace.id, recording.id))}
                  >
                    Delete
                  </button>
                </div>
              </li>
            ))}
          </ul>
        </section>
      )}

      <section className="mt-8" aria-label="Recorded meetings">
        {meetings?.length === 0 && <Empty>No meetings here yet.</Empty>}
        {meetings && meetings.length > 0 && (
          <ul className={LIST}>
            {meetings.map((meeting) => (
              <MeetingItem
                key={meeting.id}
                meeting={meeting}
                hasAgent={agentId !== null}
                onOpenMemory={onOpenMemory}
                onDelete={() => remove(ipc.deleteMeeting(namespace.id, meeting.id))}
              />
            ))}
          </ul>
        )}
        {more && meetings && (
          <button
            type="button"
            className="button mt-4"
            onClick={() => void load(meetings[meetings.length - 1].id)}
          >
            Show older
          </button>
        )}
      </section>
    </View>
  );
}

const GROUPS: [ipc.Fact["kind"], string][] = [
  ["summary", "Summary"],
  ["action_item", "Action items"],
  ["fact", "Worth remembering"],
];

function MeetingItem(props: {
  meeting: ipc.Meeting;
  hasAgent: boolean;
  onOpenMemory: () => void;
  onDelete: () => void;
}) {
  const { meeting, hasAgent, onOpenMemory, onDelete } = props;
  const [title, ...lines] = meeting.transcript.split("\n");
  const actions = meeting.facts.filter(({ kind }) => kind === "action_item").length;
  return (
    <li className="py-3">
      <details>
        <summary className="cursor-pointer">
          <span className="font-medium tabular-nums">{time.format(meeting.startedAt)}</span>
          <span className="muted ml-2">
            {title}
            {actions > 0 && ` · ${actions} action ${actions === 1 ? "item" : "items"}`}
          </span>
        </summary>
        <div className="mt-3 space-y-4">
          {GROUPS.map(([kind, label]) => {
            const facts = meeting.facts.filter((fact) => fact.kind === kind);
            return (
              facts.length > 0 && (
                <div key={kind}>
                  <h2 className="font-medium">{label}</h2>
                  <ul className="mt-1 list-disc space-y-1 pl-5">
                    {facts.map((fact) => (
                      <li key={fact.id} className="wrap-anywhere">
                        {fact.content}
                      </li>
                    ))}
                  </ul>
                </div>
              )
            );
          })}
          {!meeting.organized &&
            (hasAgent ? (
              <p className="muted">Action items appear here once your agent has read this meeting.</p>
            ) : (
              <div>
                <p className="muted">
                  To get action items, let an agent read the meetings in this namespace.
                </p>
                <button type="button" className="button mt-2" onClick={onOpenMemory}>
                  Choose an agent
                </button>
              </div>
            ))}
          <div>
            <h2 className="font-medium">Transcript</h2>
            <p className="mt-1 max-w-prose leading-relaxed wrap-anywhere whitespace-pre-wrap">
              {lines.join("\n").trim()}
            </p>
          </div>
          <button
            type="button"
            className="button"
            aria-label={`Delete the meeting of ${time.format(meeting.startedAt)}`}
            onClick={onDelete}
          >
            Delete meeting
          </button>
        </div>
      </details>
    </li>
  );
}
