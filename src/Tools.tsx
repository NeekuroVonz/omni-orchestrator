import { useCallback, useEffect, useState } from "react";
import * as ipc from "./ipc";
import { FIELD } from "./Namespaces";
import { Empty, LIST, View } from "./views";

/** One exact version, so what runs later is what was approved. */
const BROWSER: ipc.ServerCommand = {
  name: "Browser",
  command: "npx",
  args: [
    "-y",
    "@playwright/mcp@0.0.88",
    "--isolated",
    "--image-responses",
    "omit",
    "--codegen",
    "none",
  ],
  env: [],
};

const words = (text: string) => text.split(/[\s,]+/).filter(Boolean);
const lines = (text: string) =>
  text
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);

export function ToolsView({ onError }: { onError: (cause: unknown) => void }) {
  const [servers, setServers] = useState<ipc.McpServer[] | null>(null);
  const [adding, setAdding] = useState<string | null>(null);

  const load = useCallback(() => ipc.listMcpServers().then(setServers, onError), [onError]);
  useEffect(() => void load(), [load]);

  /** Resolves to whether it was added. */
  async function add(server: ipc.ServerCommand) {
    setAdding(server.name);
    let added = false;
    try {
      await ipc.addMcpServer(server);
      added = true;
    } catch (cause) {
      // The user said no, so they know.
      if (ipc.errorCode(cause) !== "denied") onError(cause);
    }
    setAdding(null);
    await load();
    return added;
  }

  const hasBrowser = servers?.some((server) => server.name === BROWSER.name);
  return (
    <View
      title="Tools"
      note="Tool servers (MCP) let agents do more, such as use a web browser. A request can use the ones listed here, and you approve each use."
    >
      {servers?.length === 0 && <Empty>No tool servers yet.</Empty>}
      {servers && servers.length > 0 && (
        <ul className={LIST}>
          {servers.map((server) => (
            <li key={server.id} className="flex flex-wrap items-start gap-x-6 gap-y-2 py-4">
              <div className="min-w-0 flex-1 basis-60">
                <h2 className="font-medium">{server.name}</h2>
                <p className="muted mt-0.5 font-mono text-xs wrap-anywhere">
                  {[server.command, ...server.args].join(" ")}
                </p>
                {server.env.length > 0 && (
                  <p className="muted mt-0.5">Receives {server.env.join(", ")}</p>
                )}
                <details className="mt-1">
                  <summary className="w-fit cursor-pointer">
                    {server.tools.length === 1 ? "1 tool" : `${server.tools.length} tools`}
                  </summary>
                  <p className="muted mt-1 font-mono text-xs leading-relaxed wrap-anywhere">
                    {server.tools.join(", ")}
                  </p>
                </details>
              </div>
              <button
                type="button"
                className="button"
                aria-label={`Remove ${server.name}`}
                onClick={() => void ipc.removeMcpServer(server.id).then(load, onError)}
              >
                Remove
              </button>
            </li>
          ))}
        </ul>
      )}
      <p role="status" className="mt-4 empty:hidden">
        {adding !== null &&
          `Adding ${adding}. After you allow it, the first start can take a minute while it downloads.`}
      </p>

      {hasBrowser === false && (
        <section className="mt-8">
          <h2 className="text-base font-medium">Web browser</h2>
          <p className="muted mt-1 max-w-prose">
            Playwright opens a separate Chrome window without your sign-ins and forgets everything
            when the step ends. It needs Node.js and Google Chrome.
          </p>
          <button
            type="button"
            className="button button-primary mt-3"
            disabled={adding !== null}
            onClick={() => void add(BROWSER)}
          >
            Add browser
          </button>
        </section>
      )}
      <NewServer disabled={adding !== null} onAdd={add} />
    </View>
  );
}

function NewServer(props: {
  disabled: boolean;
  onAdd: (server: ipc.ServerCommand) => Promise<boolean>;
}) {
  const { disabled, onAdd } = props;
  const empty = { name: "", command: "", args: "", env: "" };
  const [form, setForm] = useState(empty);
  const field = (name: keyof typeof empty) => ({
    value: form[name],
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) =>
      setForm({ ...form, [name]: event.target.value }),
    autoCapitalize: "off",
    autoCorrect: "off",
    spellCheck: false,
  });

  return (
    <form
      className="mt-10 max-w-prose"
      onSubmit={(event) => {
        event.preventDefault();
        const { name, command, args, env } = form;
        void onAdd({ name, command, args: lines(args), env: words(env) }).then(
          (added) => added && setForm(empty),
        );
      }}
    >
      <h2 className="text-base font-medium">Another server</h2>
      <p className="muted mt-1">
        It runs on this computer as you, with its own access to files and the network. Known kinds
        of secrets are masked in what agents send it, but not in what it reads by itself. Add only
        servers you trust.
      </p>
      <div className="mt-4 grid gap-4 sm:grid-cols-2">
        <label className="block">
          <span className="mb-1 block font-medium">Name</span>
          <input required maxLength={40} className={FIELD} {...field("name")} />
        </label>
        <label className="block">
          <span className="mb-1 block font-medium">Program</span>
          <input required placeholder="npx" className={`${FIELD} font-mono`} {...field("command")} />
        </label>
      </div>
      <label className="mt-4 block">
        <span className="mb-1 block font-medium">Arguments, one per line</span>
        <textarea rows={3} className={`${FIELD} py-1.5 font-mono`} {...field("args")} />
      </label>
      <label className="mt-4 block">
        <span className="mb-1 block font-medium">Environment variables it needs</span>
        <input
          placeholder="GITHUB_TOKEN"
          aria-describedby="server-env-help"
          className={`${FIELD} font-mono`}
          {...field("env")}
        />
      </label>
      <p id="server-env-help" className="muted mt-1">
        Names only. The values come from your environment each time and are not stored here.
      </p>
      <button type="submit" className="button mt-4" disabled={disabled}>
        Add server
      </button>
    </form>
  );
}
