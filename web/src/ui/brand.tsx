// The mark: the double tick of a message read, its second tick in jute.

import { cx } from "./index";

export function Mark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" aria-hidden="true" className={cx("size-8", className)}>
      <circle cx="16" cy="16" r="14.5" fill="none" stroke="currentColor" strokeWidth="2" opacity="0.55" />
      <path d="M7.5 16.5 L11.5 20.5 L19 11.5" fill="none" stroke="currentColor" strokeWidth="2.6" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M15.5 19.5 L16.5 20.5 L24 11.5" fill="none" stroke="var(--color-jute)" strokeWidth="2.6" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export function Wordmark({ className }: { className?: string }) {
  return (
    <span className={cx("inline-flex items-center gap-2", className)}>
      <Mark />
      <span className="font-display text-[1.35rem] font-bold tracking-tight">msgproxy</span>
    </span>
  );
}

const STATUSES: { word: string; ticks: 0 | 1 | 2; read?: boolean; note: string }[] = [
  { word: "queued", ticks: 0, note: "accepted, waiting for a number" },
  { word: "sending", ticks: 0, note: "on its way through one number" },
  { word: "sent", ticks: 1, note: "WhatsApp has it" },
  { word: "delivered", ticks: 2, note: "on the recipient's phone" },
  { word: "read", ticks: 2, read: true, note: "opened" },
];

/** A message's statuses, lit one after another once on load (still for reduced motion). */
export function Route({ className }: { className?: string }) {
  return (
    <ol className={cx("relative flex flex-col gap-4", className)} aria-label="A message's statuses">
      <span
        aria-hidden="true"
        className="absolute top-2 bottom-2 left-[7px] w-0.5 bg-gradient-to-b from-leaf/25 via-leaf/50 to-jute"
      />
      {STATUSES.map((s, i) => (
        <li
          key={s.word}
          className="relative flex items-baseline gap-4 pl-8 opacity-100 [animation:arrive_500ms_ease-out_both]"
          style={{ animationDelay: `${250 + i * 260}ms` }}
        >
          <span
            aria-hidden="true"
            className={cx(
              "absolute top-2 left-0 size-4 rounded-full border-2",
              s.read ? "border-jute bg-jute" : "border-leaf/70 bg-bottle",
            )}
          />
          <span className="font-display text-[1.5rem] leading-none font-semibold text-leaf">
            {s.word}
          </span>
          <Ticks count={s.ticks} read={s.read} />
          <span className="hidden text-sm text-leaf/65 xl:inline">{s.note}</span>
        </li>
      ))}
    </ol>
  );
}

function Ticks({ count, read }: { count: 0 | 1 | 2; read?: boolean }) {
  if (count === 0) return null;
  return (
    <svg
      viewBox="0 0 22 12"
      aria-hidden="true"
      className={cx("h-3 w-[22px] shrink-0", read ? "text-jute" : "text-leaf/80")}
    >
      <path d="M1 6.5 L4.5 10 L11 2" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
      {count === 2 && (
        <path d="M8 9 L9 10 L16 2" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
      )}
    </svg>
  );
}
