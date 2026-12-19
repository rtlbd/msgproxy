// The privacy policy (`/privacy`) and the terms of service (`/terms`). Public pages: a visitor
// reads them before signing up. The text is fixed; the facts that differ between deployments
// (who runs the service, how long what is kept, which payment providers) come from
// `GET /app/v1/legal`, so the pages never state a retention the server does not apply.
//
// The text is a starting point written from what the code does. The operator has it reviewed
// for their jurisdiction before launch (docs/operations.md).

import type { ReactNode } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { useLegal } from "../../api/queries";
import type { Legal } from "../../api/types";
import { Notice, Spinner } from "../../ui";
import { PublicLayout } from "../PublicLayout";

/** When the text below last changed. Change it with the text. */
export const LEGAL_UPDATED = "19 December 2026";

export function PrivacyPage() {
  return (
    <LegalPage title="Privacy policy">
      {(l) => <PrivacyText l={l} />}
    </LegalPage>
  );
}

export function TermsPage() {
  return (
    <LegalPage title="Terms of service">
      {(l) => <TermsText l={l} />}
    </LegalPage>
  );
}

function LegalPage({ title, children }: { title: string; children: (l: Legal) => ReactNode }) {
  const legal = useLegal();
  return (
    <PublicLayout>
      <h1 className="text-[2.4rem] font-bold sm:text-[3rem]">{title}</h1>
      <p className="mt-2 text-moss">Last updated {LEGAL_UPDATED}</p>
      {legal.isPending && <Spinner label="Loading" />}
      {legal.isError && <Notice tone="error">{errorMessage(legal.error)}</Notice>}
      {legal.data && <article className="mt-8 flex flex-col gap-9">{children(legal.data)}</article>}
    </PublicLayout>
  );
}

// ---- pieces ------------------------------------------------------------------------------------

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-3 leading-relaxed">
      <h2 className="text-[1.35rem] font-bold">{title}</h2>
      {children}
    </section>
  );
}

function List({ children }: { children: ReactNode }) {
  return <ul className="ml-5 flex list-disc flex-col gap-1.5 marker:text-moss">{children}</ul>;
}

/** "the operator of msgproxy", or their name when the configuration gives it. */
function we(l: Legal) {
  return l.operator ?? `the operator of ${l.service}`;
}

function days(n: number) {
  return n === 1 ? "1 day" : `${n} days`;
}

function hours(n: number) {
  return n === 1 ? "1 hour" : `${n} hours`;
}

/** How long something is kept: a number of days, or for as long as the workspace exists. */
function kept(n: number | null) {
  return n === null ? "as long as the workspace exists" : days(n);
}

function and(items: string[]) {
  if (items.length <= 1) return items.join("");
  return `${items.slice(0, -1).join(", ")} and ${items[items.length - 1]}`;
}

function Contact({ l }: { l: Legal }) {
  return (
    <>
      <p>
        {l.service} is run by <strong>{we(l)}</strong>
        {l.address ? `, ${l.address}` : ""}.
      </p>
      {l.contact_email ? (
        <p>
          Write to{" "}
          <a className="font-semibold text-bottle underline underline-offset-4" href={`mailto:${l.contact_email}`}>
            {l.contact_email}
          </a>{" "}
          with any question about this page, or to use any of the rights it describes.
        </p>
      ) : (
        <p>Write to the operator with any question about this page, or to use any of the rights it describes.</p>
      )}
    </>
  );
}

// ---- the privacy policy -----------------------------------------------------------------------

function PrivacyText({ l }: { l: Legal }) {
  const texts = l.plans.length > 0 ? l.plans : null;
  return (
    <>
      <Section title="Who we are">
        <p>
          This policy explains what {l.service} keeps about you and about the messages you send through it, why,
          for how long, and who else sees it. In it, “we” means {we(l)} and “you” means the person using the
          service.
        </p>
        <Contact l={l} />
      </Section>

      <Section title="What we keep">
        <p>About you, when you have an account:</p>
        <List>
          <li>your e-mail address and, if you give it, your name;</li>
          <li>your password, only as a one-way hash (Argon2) that cannot be turned back into the password;</li>
          <li>the secret of your authenticator app, if you turn on two-step verification;</li>
          <li>
            the logins you are signed in with: when each started and was last used, the IP address and the browser
            it came from;
          </li>
          <li>the workspaces you belong to and your role in each.</li>
        </List>
        <p>About the workspaces you send from:</p>
        <List>
          <li>the WhatsApp numbers you connect and their state;</li>
          <li>
            the messages you send: the recipient’s number, the text or template, and what became of it (sent,
            delivered, read, failed), and the messages your numbers receive;
          </li>
          <li>API keys, only as hashes, and the address of your webhook with its signing secret;</li>
          <li>an audit log of what was changed in the workspace, by whom, and from which IP address;</li>
          {l.trial_days !== null && (
            <li>
              invoices and payments: plan, period, amount and the payment provider’s reference. We never see or
              keep a card number.
            </li>
          )}
        </List>
        <p>
          We use one cookie, the login cookie, which keeps you signed in. There is no advertising, no tracking
          and no analytics service on these pages.
        </p>
      </Section>

      <Section title="Why we keep it">
        <List>
          <li>to run the service you signed up for: to send your messages and tell you what became of them;</li>
          <li>to keep your account and your workspaces secure, and to find out what happened when something goes wrong;</li>
          {l.trial_days !== null && <li>to bill you, and to keep the records the law requires of a business;</li>}
          <li>to send you the e-mails the service needs: confirming your address, resetting a password, invitations{l.trial_days !== null ? ", invoices" : ""}.</li>
        </List>
        <p>We do not sell your data, use it for advertising, or send you marketing without asking.</p>
      </Section>

      <Section title="Your recipients’ data">
        <p>
          The numbers you send to and the texts you send are your customers’ data. For that data you decide
          what is sent, to whom and why, and we process it only to carry out your instructions. You are
          responsible for having your recipients’ consent, or another lawful basis, to message them.
        </p>
      </Section>

      <Section title="Who else sees it">
        <List>
          <li>
            <strong>WhatsApp (Meta).</strong> A message is delivered by WhatsApp, so the recipient’s number and
            the text pass through it, under WhatsApp’s own terms and privacy policy.
          </li>
          {l.payments.length > 0 && (
            <li>
              <strong>{and(l.payments)}.</strong> You pay on the payment provider’s own page; it receives what it
              needs to take the payment, and tells us only whether and how much you paid.
            </li>
          )}
          <li>
            <strong>Our hosting and e-mail providers</strong>, who store and carry the data for us and may not use
            it for anything else{l.backup_days !== null ? ", including the storage that keeps our backups" : ""}.
          </li>
          <li>
            <strong>Authorities</strong>, when the law requires it. We disclose only what we must.
          </li>
        </List>
      </Section>

      <Section title="How long we keep it">
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-[0.95rem]">
            <thead>
              <tr className="border-b border-line">
                <th className="py-2 pr-4 font-semibold">What</th>
                <th className="py-2 font-semibold">How long</th>
              </tr>
            </thead>
            <tbody className="[&_td]:border-b [&_td]:border-line [&_td]:py-2 [&_td]:pr-4 [&_td]:align-top">
              <tr>
                <td>The texts of your messages</td>
                <td>
                  {texts ? (
                    <ul className="flex flex-col gap-1">
                      {texts.map((p) => (
                        <li key={p.name}>
                          {p.name} plan: {kept(p.texts_kept_days)}
                        </li>
                      ))}
                    </ul>
                  ) : (
                    "As long as your plan says; the Pricing page shows it"
                  )}
                </td>
              </tr>
              <tr>
                <td>Message statuses, received messages and webhook events</td>
                <td>{kept(l.events_days)}</td>
              </tr>
              <tr>
                <td>The audit log</td>
                <td>{kept(l.audit_days)}</td>
              </tr>
              <tr>
                <td>A login</td>
                <td>Until you log out, or {days(l.session_days)} after you logged in</td>
              </tr>
              <tr>
                <td>The e-mails we sent you (without their text)</td>
                <td>{days(l.emails_days)}</td>
              </tr>
              <tr>
                <td>A data export you asked for</td>
                <td>{hours(l.export_link_hours)}</td>
              </tr>
              {l.backup_days !== null && (
                <tr>
                  <td>Backups</td>
                  <td>About {days(l.backup_days)}, then overwritten</td>
                </tr>
              )}
              {l.trial_days !== null && (
                <tr>
                  <td>Invoices and payments</td>
                  <td>As long as the law requires us to keep accounting records</td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
        <p>
          When a workspace is deleted, everything in it is erased {days(l.deletion_grace_days)} later; until then
          its owner can cancel the deletion. When you delete your account, your account is erased at once.
          {l.backup_days !== null && ` Copies in backups disappear as the backups are overwritten.`}
        </p>
      </Section>

      <Section title="Your rights">
        <List>
          <li>
            <strong>See and take your data.</strong> A workspace’s owner can export its data from the Data page;
            the download link works for {hours(l.export_link_hours)}.
          </li>
          <li>
            <strong>Correct it.</strong> You can change your name and password on the Account page; to change
            your e-mail address, write to us.
          </li>
          <li>
            <strong>Erase it.</strong> An owner can delete a workspace on its Data page. You can delete your
            account on the Account page once you own no workspace: hand each one over, or delete it, first.
          </li>
          <li>
            <strong>Ask or object.</strong> For anything else, write to us; we answer within 30 days.
          </li>
        </List>
        <p>
          If your data reached us because one of our customers messaged you, write to that customer first: they
          decide what is done with it. We will help them answer you.
        </p>
      </Section>

      <Section title="Security">
        <p>
          Connections are encrypted, passwords and API keys are stored only as hashes, two-step verification is
          available for every account, and changes to a workspace are written to its audit log. No system is
          perfectly secure; if a breach affects your data we will tell you without undue delay.
        </p>
      </Section>

      <Section title="Changes">
        <p>
          When this policy changes, the date at the top changes with it. If a change matters to how your data is
          used, we tell you by e-mail before it takes effect.
        </p>
      </Section>
    </>
  );
}

// ---- the terms of service ---------------------------------------------------------------------

function TermsText({ l }: { l: Legal }) {
  const billing = l.trial_days !== null;
  return (
    <>
      <Section title="About these terms">
        <p>
          These terms are the agreement between you and {we(l)} for the use of {l.service}. By creating an
          account, or by using the service on behalf of a business, you accept them; if you accept them for a
          business, you confirm that you may bind it. Our{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/privacy">
            privacy policy
          </Link>{" "}
          says what we do with your data.
        </p>
        <Contact l={l} />
      </Section>

      <Section title="The service">
        <p>
          {l.service} sends WhatsApp messages from the numbers you connect, through an API and this web App, and
          tells you what became of each one. It sends every message at most once: when it cannot tell whether a
          message went out, it reports it as unknown rather than send it again.
        </p>
        <p>
          WhatsApp is not ours. It decides whether a message is delivered, and it may limit or ban a number that
          breaks its rules. We cannot promise that a message arrives, or that a number stays connected.
        </p>
      </Section>

      <Section title="Your account">
        <List>
          <li>Give a true e-mail address, and keep your password, your authenticator and your API keys secret.</li>
          <li>You are responsible for what is done with your account and your API keys. Tell us at once if you think someone else has them.</li>
          <li>A workspace’s owner decides who belongs to it and what they may do.</li>
        </List>
      </Section>

      <Section title="Acceptable use">
        <p>You may only send messages that you are allowed to send. In particular, you must not:</p>
        <List>
          <li>message people who have not agreed to hear from you, or keep messaging someone who asked you to stop;</li>
          <li>send spam, scams, phishing, malware, or anything unlawful, hateful or harassing;</li>
          <li>break WhatsApp’s terms of service or its business and commerce policies;</li>
          <li>connect a number you are not entitled to use;</li>
          <li>get around the service’s limits, or attack, probe or overload it.</li>
        </List>
        <p>
          We may stop a message, a number or a workspace that breaks these rules. Where we can, we tell you first
          and give you the chance to put it right.
        </p>
      </Section>

      <Section title="Your content">
        <p>
          What you send and store stays yours. You give us only the permission we need to run the service for
          you: to store it, send it and show it to you and your workspace. You are responsible for it, and for
          having the right to send it.
        </p>
      </Section>

      {billing && (
        <Section title="Plans and payment">
          <List>
            {l.trial_days !== null && l.trial_days > 0 && (
              <li>A new workspace starts with {days(l.trial_days)} free. No payment details are needed for it.</li>
            )}
            <li>
              The prices are on the{" "}
              <Link className="font-semibold text-bottle underline underline-offset-4" to="/pricing">
                Pricing
              </Link>{" "}
              page, with VAT where it applies.
            </li>
            <li>
              You pay each period yourself{l.payments.length > 0 ? `, through ${and(l.payments)}` : ""}. Nothing
              renews or is charged without you, and we do not store a card.
            </li>
            <li>
              If a period is not paid, sending stops after a grace period shown on the workspace’s Billing page,
              until the payment is made. Your data is kept meanwhile.
            </li>
            <li>A plan change takes effect as the Billing page describes before you confirm it.</li>
            <li>Payments are not refunded, except where the law requires it or we agree otherwise in writing.</li>
          </List>
        </Section>
      )}

      <Section title="Ending">
        <p>
          You may stop at any time: delete your workspaces on their Data page, then your account on the Account
          page. A deleted workspace is erased {days(l.deletion_grace_days)} later; export what you want to keep
          first.
        </p>
        <p>
          We may suspend or close an account or a workspace that seriously or repeatedly breaks these terms, or
          when the law requires it. If we stop offering the service, we tell you at least 30 days before, so
          that you can export your data.
        </p>
      </Section>

      <Section title="Availability and liability">
        <p>
          We work to keep the service running and your messages safe, but we provide it as it is, without a
          promise that it is always available or free of errors. We may change or maintain it; when that
          interrupts it noticeably, we tell you beforehand where we can.
        </p>
        <p>
          As far as the law allows, we are not liable for indirect losses, such as lost profit, lost business or
          lost data, nor for what WhatsApp, a payment provider or another service outside our control does. Our
          total liability for any claim is limited to what you paid us for the service in the 12 months before
          it arose. Nothing in these terms limits a liability that the law does not allow to be limited.
        </p>
      </Section>

      <Section title="Changes to these terms">
        <p>
          When these terms change, the date at the top changes with them. We tell you about a change that
          matters by e-mail at least 30 days before it takes effect. If you keep using the service after that,
          the new terms apply; if you do not accept them, you may stop using it.
        </p>
      </Section>

      <Section title="Law">
        <p>
          {l.jurisdiction
            ? `These terms are governed by the law of ${l.jurisdiction}, and its courts decide any dispute about them.`
            : "These terms are governed by the law of the country where the operator is established."}{" "}
          If a part of them cannot be enforced, the rest still applies.
        </p>
      </Section>
    </>
  );
}
