// The frame of the public pages a visitor reads before having an account: the pricing, the
// privacy policy and the terms. A bottle-green band with the wordmark, the page, and a footer
// that links the three.

import type { ReactNode } from "react";
import { Link, NavLink } from "react-router";
import { Wordmark } from "../ui/brand";
import { cx } from "../ui";

export function PublicLayout({ children, wide = false }: { children: ReactNode; wide?: boolean }) {
  const width = wide ? "max-w-[64rem]" : "max-w-[48rem]";
  return (
    <div className="flex min-h-dvh flex-col">
      <header className="bg-bottle px-5 py-5 text-leaf sm:px-10">
        <div className={cx("mx-auto flex items-center justify-between gap-4", width)}>
          <Link to="/" className="rounded">
            <Wordmark />
          </Link>
          <nav className="flex gap-4 text-[0.95rem]">
            <Link to="/login" className="rounded px-1 font-semibold">
              Log in
            </Link>
          </nav>
        </div>
      </header>
      <main className={cx("mx-auto w-full flex-1 px-5 py-10 sm:px-10", width)}>{children}</main>
      <footer className="border-t border-line px-5 py-6 sm:px-10">
        <nav aria-label="About the service" className={cx("mx-auto flex flex-wrap gap-x-6 gap-y-2 text-[0.95rem] text-moss", width)}>
          <FooterLink to="/pricing">Pricing</FooterLink>
          <FooterLink to="/privacy">Privacy policy</FooterLink>
          <FooterLink to="/terms">Terms of service</FooterLink>
        </nav>
      </footer>
    </div>
  );
}

function FooterLink({ to, children }: { to: string; children: ReactNode }) {
  return (
    <NavLink
      to={to}
      className={({ isActive }) =>
        cx("rounded underline-offset-4 hover:underline", isActive && "font-semibold text-bottle")
      }
    >
      {children}
    </NavLink>
  );
}

/** The links to the privacy policy and the terms, for the forms before logging in. */
export function LegalLinks() {
  return (
    <p className="mt-4 text-sm text-moss">
      <Link className="underline underline-offset-4" to="/privacy">
        Privacy policy
      </Link>
      {" · "}
      <Link className="underline underline-offset-4" to="/terms">
        Terms of service
      </Link>
    </p>
  );
}
