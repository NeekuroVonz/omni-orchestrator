import { useEffect, useRef, useState } from "react";
import type { ApprovalRequest } from "./ipc";

type Props = {
  request: ApprovalRequest;
  waiting: number;
  onAnswer: (approved: boolean) => void;
};

export function Approval({ request, waiting, onAnswer }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const deny = useRef<HTMLButtonElement>(null);
  const [now, setNow] = useState(Date.now);

  useEffect(() => {
    dialog.current?.showModal();
    // Without this, a long action that scrolls would have the focus.
    deny.current?.focus();
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, []);

  const seconds = Math.max(0, Math.ceil((request.expiresAt - now) / 1000));
  const remaining = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;

  return (
    <dialog
      ref={dialog}
      aria-labelledby="approval-title"
      aria-describedby="approval-action"
      onCancel={(event) => {
        event.preventDefault();
        onAnswer(false);
      }}
      // Some webviews close on a second Escape without asking first.
      onClose={() => onAnswer(false)}
      className="m-auto w-[min(32rem,calc(100vw-2rem))] rounded-xl border border-black/15 bg-white p-6 text-inherit shadow-xl backdrop:bg-black/50 dark:border-white/20 dark:bg-neutral-900"
    >
      <h2 id="approval-title" className="text-lg font-semibold tracking-tight">
        Allow this action?
      </h2>
      <p className="muted mt-1">
        {request.actor === "user" ? "Your request" : request.actor.replace(/^agent:/, "")} needs
        permission to do this:
      </p>
      <p
        id="approval-action"
        className="mt-4 max-h-60 overflow-y-auto rounded-md border border-black/10 bg-neutral-50 p-3 font-mono text-[13px] leading-relaxed break-words whitespace-pre-wrap dark:border-white/15 dark:bg-neutral-950"
      >
        {request.action}
      </p>
      <p className="muted mt-3 tabular-nums">
        Denied automatically in {remaining}.
        {waiting > 0 && ` ${waiting} more waiting.`}
      </p>
      <div className="mt-6 flex justify-end gap-2">
        <button ref={deny} type="button" className="button" onClick={() => onAnswer(false)}>
          Deny
        </button>
        <button type="button" className="button button-primary" onClick={() => onAnswer(true)}>
          Allow once
        </button>
      </div>
    </dialog>
  );
}
