// The App's building blocks. Hierarchy shows in the radius: fields are tight, panels round,
// and only the primary action is filled.

import {
  forwardRef,
  useEffect,
  useId,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type InputHTMLAttributes,
  type ReactNode,
  type SelectHTMLAttributes,
} from "react";

export function cx(...parts: (string | false | null | undefined)[]) {
  return parts.filter(Boolean).join(" ");
}

type Variant = "primary" | "secondary" | "danger" | "quiet";

const VARIANTS: Record<Variant, string> = {
  primary: "bg-bottle text-leaf hover:bg-bottle-2 disabled:bg-moss/60",
  secondary:
    "border border-bottle/40 text-bottle bg-transparent hover:bg-bottle/5 disabled:opacity-50",
  danger: "bg-brick text-white hover:bg-brick/90 disabled:opacity-50",
  quiet: "text-bottle underline-offset-4 hover:underline disabled:opacity-50 px-1!",
};

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: Variant;
  busy?: boolean;
  size?: "md" | "sm";
}

export const Button = forwardRef<HTMLButtonElement, ButtonProps>(function Button(
  { variant = "primary", busy = false, size = "md", className, children, disabled, type, ...rest },
  ref,
) {
  return (
    <button
      ref={ref}
      type={type ?? "button"}
      disabled={disabled || busy}
      aria-busy={busy || undefined}
      className={cx(
        "inline-flex items-center justify-center gap-2 rounded-field font-semibold transition-colors cursor-pointer disabled:cursor-not-allowed",
        size === "md" ? "min-h-11 px-4 text-[0.95rem]" : "min-h-9 px-3 text-sm",
        VARIANTS[variant],
        className,
      )}
      {...rest}
    >
      {busy && <Spinner />}
      {children}
    </button>
  );
});

export function Spinner({ label }: { label?: string }) {
  return (
    <span
      role={label ? "status" : undefined}
      aria-label={label}
      className="inline-block size-4 animate-spin rounded-full border-2 border-current border-r-transparent motion-reduce:animate-none"
    />
  );
}

interface FieldProps {
  label: string;
  hint?: ReactNode;
  error?: string | null;
  children: (props: { id: string; "aria-describedby"?: string; "aria-invalid"?: boolean }) => ReactNode;
}

export function Field({ label, hint, error, children }: FieldProps) {
  const id = useId();
  const hintId = hint ? `${id}-hint` : undefined;
  const errorId = error ? `${id}-error` : undefined;
  const describedBy = [hintId, errorId].filter(Boolean).join(" ") || undefined;
  return (
    <div className="flex flex-col gap-1.5">
      <label htmlFor={id} className="text-[0.92rem] font-semibold text-ink">
        {label}
      </label>
      {children({ id, "aria-describedby": describedBy, "aria-invalid": error ? true : undefined })}
      {hint && (
        <p id={hintId} className="text-sm text-moss">
          {hint}
        </p>
      )}
      {error && (
        <p id={errorId} className="text-sm font-medium text-brick">
          {error}
        </p>
      )}
    </div>
  );
}

const fieldClass =
  "w-full min-h-11 rounded-field border border-line bg-white px-3 text-ink placeholder:text-moss/70 aria-invalid:border-brick focus-visible:border-bottle";

export const Input = forwardRef<HTMLInputElement, InputHTMLAttributes<HTMLInputElement>>(
  function Input({ className, ...rest }, ref) {
    return <input ref={ref} className={cx(fieldClass, className)} {...rest} />;
  },
);

export function Select({ className, ...rest }: SelectHTMLAttributes<HTMLSelectElement>) {
  return <select className={cx(fieldClass, "pr-8", className)} {...rest} />;
}

type Tone = "error" | "info" | "success" | "warning";

const TONES: Record<Tone, string> = {
  error: "border-brick/40 bg-brick-soft text-brick",
  info: "border-sky/30 bg-sky/8 text-ink",
  success: "border-bottle/30 bg-bottle/8 text-bottle",
  warning: "border-jute/60 bg-jute-soft text-ink",
};

/** A message about the page's last action. Errors are announced to screen readers at once. */
export function Notice({
  tone = "info",
  title,
  children,
  className,
}: {
  tone?: Tone;
  title?: string;
  children?: ReactNode;
  className?: string;
}) {
  return (
    <div
      role={tone === "error" ? "alert" : "status"}
      className={cx("rounded-field border-l-4 border px-4 py-3 text-[0.95rem]", TONES[tone], className)}
    >
      {title && <p className="font-semibold">{title}</p>}
      {children && <div className={cx(title && "mt-0.5", "text-ink/90")}>{children}</div>}
    </div>
  );
}

export function Panel({
  title,
  description,
  children,
  actions,
  tone = "plain",
  className,
}: {
  title?: string;
  description?: ReactNode;
  children?: ReactNode;
  actions?: ReactNode;
  tone?: "plain" | "danger";
  className?: string;
}) {
  return (
    <section
      className={cx(
        "rounded-panel border bg-leaf p-4 shadow-[0_1px_2px_rgba(15,59,44,0.04),0_14px_32px_-22px_rgba(15,59,44,0.28)] sm:p-6",
        tone === "danger" ? "border-brick/35" : "border-line/80",
        className,
      )}
    >
      {(title || actions) && (
        <header className="mb-4 flex flex-wrap items-start justify-between gap-3">
          <div className="min-w-0">
            {title && <h2 className="text-[1.15rem] font-semibold sm:text-xl">{title}</h2>}
            {description && <p className="mt-1 max-w-[62ch] text-[0.95rem] text-moss">{description}</p>}
          </div>
          {actions}
        </header>
      )}
      {children}
    </section>
  );
}

const ROLE_STYLE: Record<string, string> = {
  owner: "bg-bottle text-leaf",
  admin: "bg-bottle/12 text-bottle",
  developer: "bg-jute-soft text-ink",
  viewer: "bg-paddy text-moss border border-line",
};

export function RoleBadge({ role }: { role: string }) {
  return (
    <span
      className={cx(
        "inline-flex items-center rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold capitalize",
        ROLE_STYLE[role] ?? ROLE_STYLE.viewer,
      )}
    >
      {role}
    </span>
  );
}

/** A modal confirmation, on the native <dialog> (focus trapping and Escape for free). */
export function ConfirmDialog({
  open,
  title,
  children,
  confirmLabel,
  tone = "danger",
  busy,
  error,
  onConfirm,
  onClose,
}: {
  open: boolean;
  title: string;
  children?: ReactNode;
  confirmLabel: string;
  tone?: "danger" | "primary";
  busy?: boolean;
  error?: string | null;
  onConfirm: () => void;
  onClose: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    if (open && !dialog.open) {
      if (typeof dialog.showModal === "function") dialog.showModal();
      else dialog.setAttribute("open", "");
    } else if (!open && dialog.open) {
      if (typeof dialog.close === "function") dialog.close();
      else dialog.removeAttribute("open");
    }
  }, [open]);
  const titleId = useId();
  return (
    <dialog
      ref={ref}
      aria-labelledby={titleId}
      onClose={onClose}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      className="m-auto w-[min(30rem,calc(100vw-2rem))] rounded-panel border border-line bg-leaf p-6 text-ink shadow-[0_24px_60px_-20px_rgba(15,59,44,0.45)] backdrop:bg-bottle/40"
    >
      {open && (
        <div className="flex flex-col gap-4">
          <h2 id={titleId} className="text-xl font-semibold">
            {title}
          </h2>
          {children && <div className="text-[0.95rem] text-ink/90">{children}</div>}
          {error && <Notice tone="error">{error}</Notice>}
          <div className="flex flex-wrap justify-end gap-2">
            <Button variant="secondary" onClick={onClose} disabled={busy}>
              Cancel
            </Button>
            <Button variant={tone} onClick={onConfirm} busy={busy}>
              {confirmLabel}
            </Button>
          </div>
        </div>
      )}
    </dialog>
  );
}

export function PageHeader({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <header className="mb-5 sm:mb-7">
      <h1 className="text-[1.75rem] font-bold tracking-tight sm:text-[2.4rem]">{title}</h1>
      {children && <p className="mt-1.5 max-w-[60ch] text-[0.95rem] text-moss sm:mt-2 sm:text-base">{children}</p>}
    </header>
  );
}

export function formatDate(iso: string) {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}

export function formatDateTime(iso: string | null | undefined) {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

/** `3 min ago`, `in 2 h`: a time near now, in words. */
export function relativeTime(iso: string | null | undefined, now = Date.now()) {
  if (!iso) return "never";
  const t = new Date(iso).getTime();
  if (Number.isNaN(t)) return iso;
  const secs = Math.round((t - now) / 1000);
  const abs = Math.abs(secs);
  const [n, unit] =
    abs < 60
      ? [abs, "s"]
      : abs < 3600
        ? [Math.round(abs / 60), "min"]
        : abs < 86400
          ? [Math.round(abs / 3600), "h"]
          : [Math.round(abs / 86400), Math.round(abs / 86400) === 1 ? "day" : "days"];
  if (abs < 5) return "just now";
  return secs < 0 ? `${n} ${unit} ago` : `in ${n} ${unit}`;
}

export function formatCount(n: number) {
  return n.toLocaleString(undefined);
}

const STATUS_STYLE: Record<string, string> = {
  queued: "bg-paddy text-moss border border-line",
  sending: "bg-paddy text-ink border border-line",
  sent: "bg-sky/12 text-sky",
  delivered: "bg-bottle/12 text-bottle",
  read: "bg-bottle text-leaf",
  failed: "bg-brick-soft text-brick",
  unknown: "bg-jute-soft text-ink",
};

/** A message's status, always in words; the colour only repeats it. */
export function StatusPill({ status }: { status: string }) {
  return (
    <span
      className={cx(
        "inline-flex items-center rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold whitespace-nowrap",
        STATUS_STYLE[status] ?? STATUS_STYLE.queued,
      )}
    >
      {status}
    </span>
  );
}

/** Text the person may copy: a key, a secret, an id. */
export function CopyField({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="flex flex-wrap items-center gap-2">
      <code
        aria-label={label}
        className="min-w-0 flex-1 rounded-field border border-line bg-white px-3 py-2 font-mono text-[0.9rem] break-all text-ink"
      >
        {value}
      </code>
      <Button
        variant="secondary"
        size="sm"
        onClick={() => {
          void navigator.clipboard?.writeText(value).then(
            () => setCopied(true),
            () => setCopied(false),
          );
        }}
      >
        {copied ? "Copied" : "Copy"}
      </Button>
    </div>
  );
}

/** A meter: how much of a limit is used. No limit: the count alone. */
export function Meter({
  label,
  used,
  limit,
  note,
}: {
  label: string;
  used: number;
  limit: number | null;
  note?: ReactNode;
}) {
  const share = limit ? Math.min(1, used / Math.max(limit, 1)) : 0;
  const tone = share >= 0.9 ? "bg-brick" : share >= 0.75 ? "bg-jute" : "bg-bottle";
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex items-baseline justify-between gap-3">
        <span className="font-semibold text-ink">{label}</span>
        <span className="text-[0.95rem] text-ink tabular-nums">
          {formatCount(used)}
          {limit !== null ? <span className="text-moss"> of {formatCount(limit)}</span> : <span className="text-moss"> (no limit)</span>}
        </span>
      </div>
      {limit !== null && (
        <div
          role="meter"
          aria-label={label}
          aria-valuemin={0}
          aria-valuemax={limit}
          aria-valuenow={Math.min(used, limit)}
          className="h-2 overflow-hidden rounded-full bg-bottle/12"
        >
          <div className={cx("h-full rounded-full", tone)} style={{ width: `${share * 100}%` }} />
        </div>
      )}
      {note && <p className="text-sm text-moss">{note}</p>}
    </div>
  );
}

/**
 * A table. On a phone (narrower than 40rem) every row becomes a card: each cell shows its
 * column's heading beside it, the first cell is the card's title, and a cell under an empty
 * heading (actions) takes the full width. `stack={false}` keeps the columns and scrolls sideways
 * instead, for tables of numbers that read across.
 */
export function Table({
  children,
  caption,
  stack = true,
  phoneRows,
}: {
  children: ReactNode;
  caption?: string;
  stack?: boolean;
  /** On a phone, show this many rows and a button for the rest (a page's preview of a list). */
  phoneRows?: number;
}) {
  const ref = useRef<HTMLTableElement>(null);
  const [rowCount, setRowCount] = useState(0);
  const [unfolded, setUnfolded] = useState(false);
  const fold = stack && phoneRows !== undefined && !unfolded ? phoneRows : undefined;
  useEffect(() => {
    const table = ref.current;
    if (!table || !stack) return;
    const label = () => {
      const rows = Array.from(table.querySelectorAll("tbody tr"));
      setRowCount(rows.length);
      rows.forEach((row, i) => {
        const folded = fold !== undefined && i >= fold;
        if (folded !== row.hasAttribute("data-folded")) row.toggleAttribute("data-folded", folded);
      });
      // A heading only screen readers read (the actions column) labels nothing on the card.
      const heads = Array.from(table.querySelectorAll("thead th")).map((h) => {
        const copy = h.cloneNode(true) as HTMLElement;
        copy.querySelectorAll(".sr-only").forEach((e) => e.remove());
        return (copy.textContent ?? "").trim();
      });
      for (const row of Array.from(table.querySelectorAll("tbody tr"))) {
        let col = 0;
        for (const cell of Array.from((row as HTMLTableRowElement).cells)) {
          const span = cell.colSpan || 1;
          const text = span === 1 ? (heads[col] ?? "") : "";
          if (cell.getAttribute("data-label") !== text) cell.setAttribute("data-label", text);
          col += span;
        }
      }
    };
    label();
    // Rows come and go with the data; headings change rarely, but cheaply checked.
    const watch = new MutationObserver(label);
    watch.observe(table, { childList: true, subtree: true });
    return () => watch.disconnect();
  }, [stack, fold]);
  const hidden = fold !== undefined ? Math.max(0, rowCount - fold) : 0;
  return (
    <div className={cx("-mx-1 px-1", stack ? "max-sm:mx-0 max-sm:px-0 sm:overflow-x-auto" : "overflow-x-auto")}>
      <table ref={ref} className={cx("w-full border-collapse text-left text-[0.95rem]", stack && "stack-table")}>
        {caption && <caption className="sr-only">{caption}</caption>}
        {children}
      </table>
      {hidden > 0 && (
        <Button variant="secondary" size="sm" className="mt-3 w-full sm:hidden" onClick={() => setUnfolded(true)}>
          Show {hidden} more
        </Button>
      )}
    </div>
  );
}

export const th = "border-b border-line py-2 pr-4 text-[0.85rem] font-semibold text-moss whitespace-nowrap";
export const td = "border-b border-line/70 py-2.5 pr-4 align-top";

/** Nothing here yet: says why, and what to do. */
export function Empty({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className="rounded-field border border-dashed border-line px-5 py-8 text-center">
      <p className="font-semibold text-ink">{title}</p>
      {children && <div className="mx-auto mt-1 max-w-[46ch] text-[0.95rem] text-moss">{children}</div>}
    </div>
  );
}
