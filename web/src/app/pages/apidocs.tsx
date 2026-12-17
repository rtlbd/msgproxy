// The API docs: every /v1 route a workspace's programs use, with examples in curl, Go, Rust and
// PHP that carry the workspace's own API address, numbers and, once given, its API key.

import { useState, useSyncExternalStore, type ReactNode } from "react";
import { Link, useLocation } from "react-router";
import { atLeast, useMe, useNumbers, useWebhook } from "../../api/queries";
import type { Workspace } from "../../api/types";
import { forgetKey, heldKey, holdKey, isApiKey, maskKey, subscribeHeldKeys } from "../../lib/heldKey";
import { Button, CopyField, Field, Input, Notice, PageHeader, Panel, Table, cx, td, th } from "../../ui";
import {
  COMMON_ERRORS,
  DELIVERY_EXAMPLE,
  EXAMPLE_SESSION_ID,
  INBOUND_EXAMPLE,
  SECTIONS,
  responseBody,
  type DocsContext,
  type Endpoint,
} from "../apidocs/endpoints";
import { LANGS, example, verifyExample, type Lang, type Method } from "../apidocs/examples";
import { Scoped, textLink } from "./scope";

export function ApiDocsPage() {
  return <Scoped title="API docs" page={ApiDocsView} />;
}

/** What the API keys page passes along when a key's Docs button is used: never the key. */
export interface DocsLinkState {
  keyName?: string;
  prefix?: string;
}

const LANG_STORE = "msgproxy.docs.lang";

function savedLang(): Lang {
  try {
    const v = localStorage.getItem(LANG_STORE);
    if (LANGS.some((l) => l.id === v)) return v as Lang;
  } catch {
    // Storage may be refused; curl it is.
  }
  return "curl";
}

function useHeldKey(workspaceId: string) {
  return useSyncExternalStore(subscribeHeldKeys, () => heldKey(workspaceId));
}

function ApiDocsView({ workspace }: { workspace: Workspace }) {
  const me = useMe();
  const developer = atLeast(workspace.role, "developer");
  const numbers = useNumbers(workspace.id);
  const webhook = useWebhook(workspace.id, developer);
  const key = useHeldKey(workspace.id);
  const [showKey, setShowKey] = useState(false);
  const [lang, setLangState] = useState<Lang>(savedLang);
  const setLang = (l: Lang) => {
    setLangState(l);
    try {
      localStorage.setItem(LANG_STORE, l);
    } catch {
      // Not remembered, then.
    }
  };

  const apiUrl = (me.data?.api_url ?? window.location.origin).replace(/\/+$/, "");
  const sessions = numbers.data?.sessions ?? [];
  const context: DocsContext = {
    sessionId: sessions[0]?.id ?? EXAMPLE_SESSION_ID,
    pool: numbers.data?.pools.find((p) => p !== "default") ?? null,
    webhookUrl: (developer && webhook.data?.endpoint?.url) || null,
  };
  // Adding numbers is for plans that allow it; the operator's numbers are only sent through.
  const selfService = (numbers.data?.limit.limit ?? 0) > 0;
  const keyOnScreen = key === null ? null : showKey ? key : maskKey(key);

  const sections = SECTIONS.map((s) => ({
    ...s,
    endpoints: s.endpoints.filter((e) => !e.selfService || selfService),
  }));
  const toc = [
    { id: "start", title: "Quick start" },
    ...sections.map((s) => ({ id: s.id, title: s.title })),
    { id: "signatures", title: "Webhook signatures" },
    { id: "limits", title: "Limits and errors" },
  ];

  return (
    <>
      <PageHeader title="API docs">
        Everything your applications need to send messages through {workspace.display_name}, with
        examples ready to copy. Give it an API key and the examples carry it.
      </PageHeader>
      <div className="grid gap-8 xl:grid-cols-[minmax(0,1fr)_14rem]">
        <div className="flex min-w-0 flex-col gap-6">
          <KeyPanel workspace={workspace} heldKey={key} showKey={showKey} setShowKey={setShowKey} developer={developer} />

          <nav aria-label="On this page" className="flex flex-wrap gap-2 xl:hidden">
            {toc.map((t) => (
              <TocLink key={t.id} id={t.id} className="rounded-full border border-line bg-white px-3 py-1 text-[0.9rem]">
                {t.title}
              </TocLink>
            ))}
          </nav>

          {/* Stays in reach while reading: below the phone's top bar, at the top on a computer. */}
          <div className="sticky top-16 z-20 -mx-4 bg-paddy/95 px-4 py-2 backdrop-blur-md sm:-mx-2 sm:px-2 lg:top-0">
            <LangPicker lang={lang} setLang={setLang} />
          </div>

          <section id="start" aria-labelledby="start-title" className="scroll-mt-36 lg:scroll-mt-20">
            <Panel>
              <h2 id="start-title" className="mb-3 text-[1.35rem] font-bold sm:text-2xl">
                Quick start
              </h2>
              <ol className="mb-5 flex max-w-[66ch] list-decimal flex-col gap-2 pl-5">
                <li>
                  Every request goes to this address, with JSON in and JSON out:
                  <div className="mt-2">
                    <CopyField label="API address" value={apiUrl} />
                  </div>
                </li>
                <li>
                  Every request carries the key: <code className="font-mono text-[0.9rem]">Authorization: Bearer mpk_…</code>.
                  {key === null && (
                    <> The examples read it from the environment variable <code className="font-mono text-[0.9rem]">MSGPROXY_KEY</code>.</>
                  )}
                </li>
                <li>Send your first message:</li>
              </ol>
              <CodeExample
                lang={lang}
                label="First message"
                display={example(lang, apiUrl, SECTIONS[0]!.endpoints[0]!.request(context), keyOnScreen)}
                copy={example(lang, apiUrl, SECTIONS[0]!.endpoints[0]!.request(context), key)}
              />
              <p className="mt-4 max-w-[66ch] text-[0.95rem] text-moss">
                The answer is <code className="font-mono">202</code> with the message&apos;s{" "}
                <code className="font-mono">id</code>. Follow it with{" "}
                <TocLink id="get-message" className={textLink}>
                  GET /v1/messages/{"{id}"}
                </TocLink>{" "}
                or, better, a{" "}
                <TocLink id="webhook" className={textLink}>
                  webhook
                </TocLink>
                . Every answer has an <code className="font-mono">X-Request-Id</code> header: quote it when you ask for help.
                {key !== null && " Keep the key in an environment variable or a secret store in your own code, not in the source."}
              </p>
            </Panel>
          </section>

          {sections.map((s) => (
            <section key={s.id} id={s.id} aria-labelledby={`${s.id}-title`} className="flex scroll-mt-36 lg:scroll-mt-20 flex-col gap-4">
              <header>
                <h2 id={`${s.id}-title`} className="text-[1.35rem] font-bold sm:text-2xl">
                  {s.title}
                </h2>
                <p className="mt-1 max-w-[66ch] text-[0.95rem] text-moss">{s.intro}</p>
              </header>
              {s.id === "numbers" && !selfService && (
                <Notice>
                  Your plan does not let {workspace.display_name} add numbers itself: the operator adds
                  them. Messages go through them all the same.
                </Notice>
              )}
              {s.endpoints.map((e) => (
                <EndpointCard key={e.id} endpoint={e} lang={lang} apiUrl={apiUrl} context={context} keyOnScreen={keyOnScreen} keyText={key} />
              ))}
              {s.id === "webhook" && <WebhookPayloads />}
            </section>
          ))}

          <section id="signatures" aria-labelledby="signatures-title" className="scroll-mt-36 lg:scroll-mt-20">
            <Panel>
              <h2 id="signatures-title" className="mb-2 text-[1.35rem] font-bold sm:text-2xl">
                Webhook signatures
              </h2>
              <p className="mb-4 max-w-[66ch] text-[0.95rem] text-moss">
                Check every delivery before you trust it. The signature is{" "}
                <code className="font-mono">sha256=</code> and the hex HMAC-SHA256, under the
                endpoint&apos;s secret, of the timestamp header, a dot and the raw body. Use the bytes
                as received, not JSON parsed and written again. A delivery can come twice: keep the{" "}
                <code className="font-mono">X-Msgproxy-Event-Id</code> values you have processed and
                ignore repeats.
              </p>
              <CodeExample lang={lang} label="Verify a webhook signature" display={verifyExample(lang)} copy={verifyExample(lang)} shell />
            </Panel>
          </section>

          <section id="limits" aria-labelledby="limits-title" className="scroll-mt-36 lg:scroll-mt-20">
            <Panel>
              <h2 id="limits-title" className="mb-2 text-[1.35rem] font-bold sm:text-2xl">
                Limits and errors
              </h2>
              <p className="mb-4 max-w-[66ch] text-[0.95rem] text-moss">
                Every request counts against the plan&apos;s rate; accepted messages count against its
                daily and monthly quota. Each 429 has a <code className="font-mono">Retry-After</code>{" "}
                header in seconds. Errors look like{" "}
                <code className="font-mono text-[0.9rem]">{`{"error": {"code": "…", "message": "…"}}`}</code>.
              </p>
              <Table caption="Rate limit headers">
                <thead>
                  <tr>
                    <th className={th}>Header</th>
                    <th className={th}>Meaning</th>
                  </tr>
                </thead>
                <tbody>
                  {[
                    ["X-RateLimit-Limit", "The plan's requests per minute"],
                    ["X-RateLimit-Remaining", "Requests that can be made right now without waiting"],
                    ["X-RateLimit-Reset", "Seconds until the allowance is full again"],
                  ].map(([h, m]) => (
                    <tr key={h}>
                      <td className={cx(td, "font-mono text-[0.88rem] whitespace-nowrap")}>{h}</td>
                      <td className={td}>{m}</td>
                    </tr>
                  ))}
                </tbody>
              </Table>
              <div className="mt-5">
                <Table caption="Errors every route can answer">
                  <thead>
                    <tr>
                      <th className={th}>Status and code</th>
                      <th className={th}>When</th>
                    </tr>
                  </thead>
                  <tbody>
                    {COMMON_ERRORS.map(([c, m]) => (
                      <tr key={c}>
                        <td className={cx(td, "font-mono text-[0.88rem] whitespace-nowrap")}>{c}</td>
                        <td className={td}>{m}</td>
                      </tr>
                    ))}
                  </tbody>
                </Table>
              </div>
            </Panel>
          </section>
        </div>

        <nav aria-label="Sections" className="hidden xl:block">
          <div className="sticky top-6 flex flex-col gap-1 border-l border-line pl-4">
            <p className="mb-1 text-[0.85rem] font-semibold text-moss">On this page</p>
            {toc.map((t) => (
              <TocLink key={t.id} id={t.id} className="py-0.5 text-[0.95rem] hover:text-bottle">
                {t.title}
              </TocLink>
            ))}
          </div>
        </nav>
      </div>
    </>
  );
}

function TocLink({ id, className, children }: { id: string; className?: string; children: ReactNode }) {
  return (
    <a
      href={`#${id}`}
      className={className}
      onClick={(e) => {
        const target = document.getElementById(id);
        if (!target) return;
        e.preventDefault();
        target.scrollIntoView({ behavior: "smooth", block: "start" });
      }}
    >
      {children}
    </a>
  );
}

// ---- The key -------------------------------------------------------------------------------------

function KeyPanel({
  workspace,
  heldKey: key,
  showKey,
  setShowKey,
  developer,
}: {
  workspace: Workspace;
  heldKey: string | null;
  showKey: boolean;
  setShowKey: (v: boolean) => void;
  developer: boolean;
}) {
  const hint = (useLocation().state ?? {}) as DocsLinkState;
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const use = () => {
    const v = value.trim();
    if (!isApiKey(v)) {
      setError("That is not an API key: it is mpk_ and 64 characters 0–9 and a–f.");
      return;
    }
    if (hint.prefix && !v.startsWith(hint.prefix)) {
      setError(`That key does not start with ${hint.prefix}: it is not the key ${hint.keyName ?? "you chose"}.`);
      return;
    }
    holdKey(workspace.id, v);
    setValue("");
    setError(null);
  };
  const keysLink = developer ? (
    <Link className={textLink} to={`/w/${workspace.id}/keys`}>
      API keys
    </Link>
  ) : (
    "API keys (developers and admins make them)"
  );

  if (key !== null) {
    return (
      <Panel title="Your examples carry this key">
        <div className="flex flex-wrap items-center gap-2">
          <code aria-label="API key in the examples" className="min-w-0 flex-1 rounded-field border border-line bg-white px-3 py-2 font-mono text-[0.9rem] break-all">
            {showKey ? key : maskKey(key)}
          </code>
          <Button size="sm" variant="secondary" onClick={() => setShowKey(!showKey)}>
            {showKey ? "Hide" : "Show"}
          </Button>
          <Button
            size="sm"
            variant="secondary"
            onClick={() => {
              setShowKey(false);
              forgetKey(workspace.id);
            }}
          >
            Forget it
          </Button>
        </div>
        <p className="mt-3 max-w-[66ch] text-[0.92rem] text-moss">
          On screen the key is hidden; the Copy buttons copy it whole. It stays in this tab only: it
          is not saved or sent anywhere, and reloading the page forgets it.
        </p>
      </Panel>
    );
  }
  return (
    <Panel
      title={hint.keyName ? `Use ${hint.keyName} in the examples` : "Fill in your API key"}
      description={
        hint.prefix ? (
          <>
            Paste the whole key that starts <code className="font-mono">{hint.prefix}</code>. msgproxy
            showed it once, when it was made, and keeps only a fingerprint of it, so it cannot show
            it again. Lost it? Make a new one on {keysLink}.
          </>
        ) : (
          <>Paste a key of this workspace and every example below carries it. A key is shown only once, when it is made on {keysLink}; that page can open these docs with a new key already in.</>
        )
      }
    >
      <form
        className="flex flex-col gap-3 sm:flex-row sm:items-end"
        onSubmit={(e) => {
          e.preventDefault();
          use();
        }}
      >
        <div className="flex-1">
          <Field label="API key" error={error}>
            {(p) => (
              <Input
                {...p}
                type="password"
                autoComplete="off"
                spellCheck={false}
                placeholder="mpk_…"
                value={value}
                onChange={(e) => {
                  setValue(e.target.value);
                  setError(null);
                }}
              />
            )}
          </Field>
        </div>
        <Button type="submit" disabled={!value.trim()}>
          Use in examples
        </Button>
      </form>
      <p className="mt-3 text-[0.92rem] text-moss">It stays in this tab only: not saved, not sent anywhere. Reloading forgets it.</p>
    </Panel>
  );
}

// ---- Examples ------------------------------------------------------------------------------------

function LangPicker({ lang, setLang, className }: { lang: Lang; setLang: (l: Lang) => void; className?: string }) {
  return (
    <div role="group" aria-label="Language of the examples" className={cx("inline-flex rounded-field border border-line bg-white p-1 shadow-sm", className)}>
      {LANGS.map((l) => (
        <button
          key={l.id}
          type="button"
          aria-pressed={lang === l.id}
          onClick={() => setLang(l.id)}
          className={cx(
            "min-h-9 rounded-[0.45rem] px-3.5 text-[0.95rem] font-semibold",
            lang === l.id ? "bg-bottle text-leaf" : "text-moss hover:bg-paddy",
          )}
        >
          {l.label}
        </button>
      ))}
    </div>
  );
}

function CodeExample({
  lang,
  label,
  display,
  copy,
  shell = false,
}: {
  lang: Lang;
  label: string;
  /** What is shown: the key hidden. */
  display: string;
  /** What Copy copies: the key whole. */
  copy: string;
  /** The "curl" example is a shell snippet, not a curl call. */
  shell?: boolean;
}) {
  const [copied, setCopied] = useState(false);
  const name = shell && lang === "curl" ? "Shell" : (LANGS.find((l) => l.id === lang)?.label ?? lang);
  return (
    <figure className="overflow-hidden rounded-field bg-bottle">
      <figcaption className="flex items-center justify-between gap-2 border-b border-leaf/10 px-4 py-1.5 text-[0.82rem] text-leaf/70">
        <span>{name}</span>
        <button
          type="button"
          aria-label={`Copy: ${label}, ${name}`}
          className="rounded px-2 py-1 font-semibold text-leaf hover:bg-leaf/10"
          onClick={() => {
            void navigator.clipboard?.writeText(copy).then(
              () => {
                setCopied(true);
                window.setTimeout(() => setCopied(false), 2000);
              },
              () => setCopied(false),
            );
          }}
        >
          {copied ? "Copied" : "Copy"}
        </button>
      </figcaption>
      <pre aria-label={`${label}, ${name}`} className="overflow-x-auto p-4 font-mono text-[0.8rem] leading-relaxed text-leaf sm:text-[0.82rem]">
        {display}
      </pre>
    </figure>
  );
}

const METHOD_STYLE: Record<Method, string> = {
  GET: "bg-bottle/12 text-bottle",
  POST: "bg-jute-soft text-ink",
  PUT: "bg-paddy text-ink border border-line",
  DELETE: "bg-brick-soft text-brick",
};

function EndpointCard({
  endpoint: e,
  lang,
  apiUrl,
  context,
  keyOnScreen,
  keyText,
}: {
  endpoint: Endpoint;
  lang: Lang;
  apiUrl: string;
  context: DocsContext;
  keyOnScreen: string | null;
  keyText: string | null;
}) {
  const req = e.request(context);
  const body = responseBody(e, context);
  return (
    <article id={e.id} aria-labelledby={`${e.id}-title`} className="scroll-mt-36 lg:scroll-mt-20">
      <Panel>
        <header className="mb-3">
          <h3 id={`${e.id}-title`} className="text-[1.1rem] font-semibold sm:text-[1.2rem]">
            {e.title}
          </h3>
          <p className="mt-1.5 flex flex-wrap items-center gap-2">
            <span className={cx("rounded px-2 py-0.5 font-mono text-[0.8rem] font-bold", METHOD_STYLE[e.method])}>{e.method}</span>
            <code className="font-mono text-[0.92rem] break-all">{e.path}</code>
          </p>
          <p className="mt-2 max-w-[66ch] text-[0.95rem] text-ink/90">{e.summary}</p>
        </header>
        {e.params && (
          <div className="mb-4">
            <Table caption={e.paramsAre === "query" ? "Query parameters" : "Fields"}>
              <thead>
                <tr>
                  <th className={th}>{e.paramsAre === "query" ? "Parameter" : "Field"}</th>
                  <th className={th}>Type</th>
                  <th className={th}>Meaning</th>
                </tr>
              </thead>
              <tbody>
                {e.params.map((p) => (
                  <tr key={p.name}>
                    <td className={cx(td, "font-mono text-[0.86rem] whitespace-nowrap")}>{p.name}</td>
                    <td className={cx(td, "text-[0.9rem] whitespace-nowrap text-moss")}>{p.type}</td>
                    <td className={cx(td, "text-[0.92rem]")}>{p.description}</td>
                  </tr>
                ))}
              </tbody>
            </Table>
          </div>
        )}
        <CodeExample
          lang={lang}
          label={e.title}
          display={example(lang, apiUrl, req, keyOnScreen)}
          copy={example(lang, apiUrl, req, keyText)}
        />
        <details className="group mt-3">
          <summary className="cursor-pointer font-semibold text-bottle">
            Answer: <span className="font-mono text-[0.92rem]">{e.response.status}</span>
          </summary>
          {body !== undefined && body !== null ? (
            <pre aria-label={`Answer: ${e.title}`} className="mt-2 overflow-x-auto rounded-field border border-line bg-white p-4 font-mono text-[0.8rem] leading-relaxed">
              {JSON.stringify(body, null, 2)}
            </pre>
          ) : (
            <p className="mt-2 text-[0.92rem] text-moss">No body.</p>
          )}
        </details>
        {e.errors && e.errors.length > 0 && (
          <p className="mt-3 text-[0.9rem] text-moss">
            Errors to handle:{" "}
            {e.errors.map((x, i) => (
              <span key={x}>
                {i > 0 && ", "}
                <code className="font-mono text-ink">{x}</code>
              </span>
            ))}
            .
          </p>
        )}
      </Panel>
    </article>
  );
}

function WebhookPayloads() {
  return (
    <Panel title="What your endpoint receives" description="A status change of a message, and a message someone wrote to one of your numbers (message.received).">
      <div className="flex flex-col gap-4">
        <pre aria-label="A delivery" className="overflow-x-auto rounded-field border border-line bg-white p-4 font-mono text-[0.8rem] leading-relaxed">
          {DELIVERY_EXAMPLE}
        </pre>
        <pre aria-label="An inbound message" className="overflow-x-auto rounded-field border border-line bg-white p-4 font-mono text-[0.8rem] leading-relaxed">
          {INBOUND_EXAMPLE}
        </pre>
        <p className="max-w-[66ch] text-[0.92rem] text-moss">
          To answer from the same number, send with <code className="font-mono">&quot;session&quot;</code> set
          to <code className="font-mono">data.session.id</code>. Events can arrive out of order: the
          message&apos;s <code className="font-mono">status</code> and{" "}
          <code className="font-mono">updated_at</code> say what is current.
        </p>
      </div>
    </Panel>
  );
}
