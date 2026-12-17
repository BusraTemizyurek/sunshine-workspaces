import type { Message, MessageStatus } from "@workspaces/contract";
import { type FormEvent, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, errorText } from "../api-client.js";
import { createNormalizer } from "../lib/transcript/normalize.js";
import { buildView, type View, viewSignature } from "../lib/transcript/view-model.js";
import { hasPendingMessages } from "../lib/workspace-lifecycle.js";
import { type Expanded, Thread, ThreadSkeleton, Working } from "./transcript.js";

const FAST_MS = 2000;
const SLOW_MS = 20_000;
const STICK_PX = 160;

/**
 * The workspace conversation: a read-only transcript rebuilt from the
 * session log plus a composer. Polls with chained timeouts, never in parallel.
 */
export const Conversation = ({
  ns,
  wsKey,
  waking = false,
  ended = false,
  onStatus,
  onBusy,
}: {
  ns: string;
  wsKey: string;
  /** The box is hibernated or resuming, so a queued message is waiting for it to wake. */
  waking?: boolean;
  /** Terminated: history only, no new messages. */
  ended?: boolean;
  onStatus?: (status: MessageStatus | undefined) => void;
  onBusy?: (busy: boolean | undefined) => void;
}) => {
  const [view, setView] = useState<View>();
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [pending, setPending] = useState<boolean>();
  const [error, setError] = useState("");
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  const state = useRef({
    normalizer: createNormalizer(),
    offset: 0,
    signature: "",
    messages: [] as Message[],
  });
  const logRef = useRef<HTMLDivElement>(null);
  const painted = useRef(false);
  const wasNearBottom = useRef(true);
  const kick = useRef<() => void>(() => {});

  const refresh = useCallback(async () => {
    const s = state.current;
    const list = await api.listMessages(ns, wsKey);
    s.messages = list.items;
    setPending(hasPendingMessages(list.items));
    for (;;) {
      const page = await api.getSession(ns, wsKey, s.offset);
      s.normalizer.push(page.lines);
      s.offset = page.nextOffset;
      if (!page.more) {
        break;
      }
    }
    const next = buildView(s.normalizer.turns(), list.items);
    const signature = viewSignature(next, list.items);
    if (signature !== s.signature) {
      s.signature = signature;
      const log = logRef.current;
      wasNearBottom.current =
        !log || document.documentElement.scrollHeight - (scrollY + innerHeight) < STICK_PX;
      setView(next);
    }
  }, [
    ns,
    wsKey,
  ]);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let stopped = false;
    let running = false;
    const tick = async () => {
      timer = undefined;
      if (stopped || running) {
        return;
      }
      if (!document.hidden) {
        running = true;
        try {
          await refresh();
          setError("");
        } catch (e) {
          setError(errorText(e));
        } finally {
          running = false;
        }
      }
      if (!stopped) {
        timer = setTimeout(tick, hasPendingMessages(state.current.messages) ? FAST_MS : SLOW_MS);
      }
    };
    kick.current = () => {
      if (timer !== undefined) {
        clearTimeout(timer);
        void tick();
      }
    };
    const onVisible = () => {
      if (!document.hidden) {
        kick.current();
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    void tick();
    return () => {
      stopped = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [
    refresh,
  ]);

  useLayoutEffect(() => {
    if (!view) {
      return;
    }
    const bottom = document.documentElement.scrollHeight;
    if (!painted.current) {
      painted.current = true;
      scrollTo(0, bottom);
    } else if (wasNearBottom.current) {
      scrollTo({
        top: bottom,
        behavior: "smooth",
      });
    }
  }, [
    view,
  ]);

  const status = view?.status;
  useEffect(() => {
    onBusy?.(sending ? true : pending);
  }, [
    onBusy,
    pending,
    sending,
  ]);

  useEffect(() => {
    onStatus?.(status);
  }, [
    onStatus,
    status,
  ]);

  const expanded: Expanded = {
    isOpen: (key) => open.has(key),
    toggle: (key) =>
      setOpen((prev) => {
        const next = new Set(prev);
        if (!next.delete(key)) {
          next.add(key);
        }
        return next;
      }),
  };

  const onReveal = () =>
    setOpen(
      (prev) =>
        new Set([
          ...prev,
          ...(view?.live?.reveal ?? []),
        ]),
    );

  const onSubmit = async (e?: FormEvent) => {
    e?.preventDefault();
    if (!text.trim() || sending) {
      return;
    }
    setSending(true);
    setError("");
    try {
      await api.sendMessage(ns, wsKey, text);
      setPending(true);
      setText("");
      wasNearBottom.current = true;
      kick.current();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setSending(false);
    }
  };

  return (
    <section className="conversation">
      <div className="thread" ref={logRef} role="log" aria-live="polite" aria-label="Conversation">
        {view ? (
          <>
            {view.items.length ? null : (
              <p className="faint t-empty">No messages yet. Send one to start the agent.</p>
            )}
            <Thread items={view.items} expanded={expanded} />
            <Working status={view.status} live={view.live} waking={waking} onReveal={onReveal} />
          </>
        ) : (
          <ThreadSkeleton />
        )}
      </div>
      {ended ? (
        <p className="faint t-empty">This workspace is terminated; it takes no new messages.</p>
      ) : (
        <form className="composer" onSubmit={onSubmit}>
          <textarea
            name="text"
            aria-label="Message"
            value={text}
            placeholder="Ask the agent…  (Ctrl/⌘ + Enter to send)"
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                void onSubmit();
              }
            }}
          />
          {error ? (
            <div className="form-error" role="alert">
              {error}
            </div>
          ) : null}
          <div className="form-actions">
            <button type="submit" className="btn primary" disabled={sending || !text.trim()}>
              Send
            </button>
          </div>
        </form>
      )}
    </section>
  );
};
