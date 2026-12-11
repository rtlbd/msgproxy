// The App's building blocks. Hierarchy shows in the radius: fields are tight, panels round,
// and only the primary action is filled.

import {
  forwardRef,
  useEffect,
  useId,
  useRef,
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

type Tone = "error" | "info" | "success";

const TONES: Record<Tone, string> = {
  error: "border-brick/40 bg-brick-soft text-brick",
  info: "border-sky/30 bg-sky/8 text-ink",
  success: "border-bottle/30 bg-bottle/8 text-bottle",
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
        "rounded-panel border bg-leaf p-5 sm:p-6",
        tone === "danger" ? "border-brick/35" : "border-line",
        className,
      )}
    >
      {(title || actions) && (
        <header className="mb-4 flex flex-wrap items-start justify-between gap-3">
          <div className="min-w-0">
            {title && <h2 className="text-xl font-semibold">{title}</h2>}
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
    <header className="mb-6">
      <h1 className="text-[2rem] font-bold sm:text-[2.4rem]">{title}</h1>
      {children && <p className="mt-2 max-w-[60ch] text-moss">{children}</p>}
    </header>
  );
}

export function formatDate(iso: string) {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}
