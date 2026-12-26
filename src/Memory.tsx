import { useCallback, useEffect, useState } from "react";
import * as ipc from "./ipc";
import { ModelList, type Models } from "./Models";
import { Empty, isReady, LIST, time, View } from "./views";

const PAGE = 50;
const KIND: Record<ipc.Fact["kind"], string> = {
  fact: "Fact",
  summary: "Summary",
  action_item: "Action item",
};

type Props = {
  namespace: ipc.Namespace;
  agents: ipc.AgentInfo[];
  models: Models;
  onDelete: () => void;
  onError: (cause: unknown) => void;
};

export function MemoryView({ namespace, agents, models, onDelete, onError }: Props) {
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<ipc.Hit[] | null>(null);

  async function search(event: React.FormEvent) {
    event.preventDefault();
    try {
      setHits(await ipc.searchMemory(namespace.id, query, 20));
    } catch (cause) {
      onError(cause);
    }
  }

  return (
    <View
      title="Memory"
      note={`Finished requests, meetings and facts in ${namespace.name}. New requests here receive the ones that match.`}
      action={
        <button type="button" className="button" onClick={onDelete}>
          Delete namespace
        </button>
      }
    >
      <form role="search" className="flex gap-2" onSubmit={search}>
        <input
          type="search"
          aria-label={`Search ${namespace.name}`}
          required
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            if (event.target.value === "") setHits(null);
          }}
          className="min-h-8 min-w-0 flex-1 rounded-md border border-black/15 bg-white px-3 dark:border-white/20 dark:bg-neutral-900"
        />
        <button type="submit" className="button">
          Search
        </button>
      </form>
      <div role="status" className={hits ? "mt-6" : undefined}>
        {hits?.length === 0 && <Empty>Nothing here matches. Try fewer or different words.</Empty>}
        {hits && hits.length > 0 && (
          <ul className={LIST}>
            {hits.map((hit) => (
              <HitItem key={`${hit.source}-${hit.id}`} hit={hit} />
            ))}
          </ul>
        )}
      </div>

      <Facts namespace={namespace} agents={agents} onError={onError} />

      <section className="mt-10">
        <h2 className="mb-3 text-base font-medium">Search by meaning</h2>
        <ModelList models={models} only={["search"]} />
      </section>
    </View>
  );
}

function HitItem({ hit }: { hit: ipc.Hit }) {
  const [first, ...rest] = hit.content.split("\n");
  const body = rest.join("\n").trim();
  const title = (
    <>
      {first}
      <span className="muted ml-2 tabular-nums">{time.format(hit.createdAt)}</span>
    </>
  );
  return (
    <li className="py-3">
      {body ? (
        <details>
          <summary className="cursor-pointer wrap-anywhere">{title}</summary>
          <p className="mt-2 leading-relaxed wrap-anywhere whitespace-pre-wrap">{body}</p>
        </details>
      ) : (
        <p className="wrap-anywhere">{title}</p>
      )}
    </li>
  );
}

function Facts(props: {
  namespace: ipc.Namespace;
  agents: ipc.AgentInfo[];
  onError: (cause: unknown) => void;
}) {
  const { namespace, agents, onError } = props;
  const [status, setStatus] = useState<ipc.MemoryStatus | null>(null);
  const [facts, setFacts] = useState<ipc.Fact[]>([]);
  const [more, setMore] = useState(false);

  const load = useCallback(
    async (before: number | null) => {
      try {
        const [page, now] = await Promise.all([
          ipc.listFacts(namespace.id, before, PAGE),
          ipc.memoryStatus(namespace.id),
        ]);
        setFacts((current) => (before === null ? page : [...current, ...page]));
        setMore(page.length === PAGE);
        setStatus(now);
      } catch (cause) {
        onError(cause);
      }
    },
    [namespace.id, onError],
  );
  useEffect(() => {
    void load(null);
    const listener = ipc.onMemoryChanged(() => void load(null));
    return () => void listener.then((stop) => stop());
  }, [load]);

  const chosen = status?.agentId ?? null;
  const agent = agents.find(({ id }) => id === chosen);
  const options = agents.filter((agent) => isReady(agent) || agent.id === chosen);
  const waiting = `${status?.waiting} ${status?.waiting === 1 ? "entry" : "entries"}`;

  return (
    <section className="mt-10">
      <h2 className="text-base font-medium">Facts and action items</h2>
      <div className="mt-3 flex flex-wrap items-center gap-x-3 gap-y-1">
        <label htmlFor="memory-agent">Picked out by</label>
        <select
          id="memory-agent"
          disabled={status === null}
          value={chosen ?? ""}
          onChange={(event) =>
            void ipc
              .setMemoryAgent(namespace.id, event.target.value || null)
              .then(() => load(null), onError)
          }
          aria-describedby="memory-agent-help"
          className="min-h-8 max-w-full min-w-0 rounded-md border border-black/15 bg-white px-2 dark:border-white/20 dark:bg-neutral-900"
        >
          <option value="">No one (off)</option>
          {options.map(({ id, name }) => (
            <option key={id} value={id}>
              {name}
            </option>
          ))}
        </select>
      </div>
      <p id="memory-agent-help" className="muted mt-2 max-w-prose">
        {agent
          ? `${agent.name} reads finished requests and meeting transcripts in ${namespace.name} in the background. ${
              agent.capabilities.includes("local")
                ? "It runs on this computer."
                : "They leave this computer, with known kinds of secrets masked."
            }`
          : `The agent you choose reads all finished requests and meeting transcripts in ${namespace.name} in the background, without asking each time. Unless it runs on this computer, they leave it.`}
      </p>
      <p role="status" className="mt-2 empty:hidden">
        {chosen === null || !status
          ? null
          : status.working
            ? `Reading. ${waiting} left.`
            : agent && !isReady(agent)
              ? `${agent.name} is not ready. Open Agents to see what it needs. ${waiting} waiting.`
              : status.problem
                ? `Could not finish. ${status.problem}. ${waiting} waiting.`
                : status.waiting > 0
                  ? `${waiting} waiting. They are read when the app is idle.`
                  : null}
      </p>
      {facts.length > 0 && (
        <ul className={`mt-4 ${LIST}`}>
          {facts.map((fact) => (
            <li key={fact.id} className="flex flex-wrap items-baseline gap-x-6 gap-y-1 py-3">
              <span className="min-w-0 flex-1 basis-72 wrap-anywhere">{fact.content}</span>
              <span className="muted">{KIND[fact.kind]}</span>
            </li>
          ))}
        </ul>
      )}
      {more && (
        <button
          type="button"
          className="button mt-4"
          onClick={() => void load(facts[facts.length - 1].id)}
        >
          Show older
        </button>
      )}
    </section>
  );
}
