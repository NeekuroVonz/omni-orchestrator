import { useEffect, useRef, useState } from "react";
import { createNamespace, errorMessage, type Namespace } from "./ipc";

const NEW = "new";
export const FIELD =
  "min-h-8 w-full min-w-0 rounded-md border border-black/15 bg-white px-2 dark:border-white/20 dark:bg-neutral-900";
const KINDS: Record<Namespace["kind"], string> = {
  project: "Project",
  business: "Business",
  personal: "Personal",
};

export function NamespaceSwitcher(props: {
  namespaces: Namespace[];
  current: Namespace | undefined;
  onSwitch: (id: number) => void;
  onNew: () => void;
}) {
  const { namespaces, current, onSwitch, onNew } = props;
  return (
    <label className="min-w-0 flex-1 basis-32 md:mb-3 md:flex-none">
      <span className="muted mb-1 block text-xs">Namespace</span>
      <select
        value={current?.id ?? ""}
        onChange={(event) =>
          event.target.value === NEW ? onNew() : onSwitch(Number(event.target.value))
        }
        className={FIELD}
      >
        {namespaces.map(({ id, name }) => (
          <option key={id} value={id}>
            {name}
          </option>
        ))}
        <option value={NEW}>New namespace…</option>
      </select>
    </label>
  );
}

export function NewNamespace(props: {
  onCreated: (namespace: Namespace) => void;
  onClose: () => void;
}) {
  const { onCreated, onClose } = props;
  const dialog = useRef<HTMLDialogElement>(null);
  const [name, setName] = useState("");
  const [kind, setKind] = useState<Namespace["kind"]>("project");
  const [error, setError] = useState<string | null>(null);

  useEffect(() => dialog.current?.showModal(), []);

  return (
    <dialog
      ref={dialog}
      aria-labelledby="namespace-title"
      onClose={onClose}
      className="m-auto w-[min(26rem,calc(100vw-2rem))] rounded-xl border border-black/15 bg-white p-6 text-inherit shadow-xl backdrop:bg-black/40 dark:border-white/20 dark:bg-neutral-900"
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          createNamespace(name, kind).then(onCreated, (cause) => setError(errorMessage(cause)));
        }}
      >
        <h2 id="namespace-title" className="text-lg font-semibold tracking-tight">
          New namespace
        </h2>
        <p className="muted mt-1">
          Requests and memory stay in the namespace they were made in. Folders are shared.
        </p>
        <label className="mt-4 block">
          <span className="mb-1 block font-medium">Name</span>
          <input
            autoFocus
            required
            maxLength={60}
            value={name}
            onChange={(event) => setName(event.target.value)}
            aria-invalid={error !== null}
            aria-describedby={error ? "namespace-error" : undefined}
            className={FIELD}
          />
        </label>
        {error && (
          <p id="namespace-error" role="alert" className="mt-1 text-red-700 dark:text-red-400">
            {error}
          </p>
        )}
        <label className="mt-4 block">
          <span className="mb-1 block font-medium">Used for</span>
          <select
            value={kind}
            onChange={(event) => setKind(event.target.value as Namespace["kind"])}
            className={FIELD}
          >
            {Object.entries(KINDS).map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </select>
        </label>
        <div className="mt-6 flex justify-end gap-2">
          <button type="button" className="button" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="button button-primary">
            Create namespace
          </button>
        </div>
      </form>
    </dialog>
  );
}
