// The frame of the pages before logging in: the route of a message on bottle green, the form
// on paddy. On a phone the route folds into a band above the form.

import type { ReactNode } from "react";
import { Link } from "react-router";
import { Route, Wordmark } from "../ui/brand";
import { LegalLinks } from "./PublicLayout";

export function AuthLayout({
  title,
  intro,
  children,
  footer,
}: {
  title: string;
  intro?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
}) {
  return (
    <div className="grid min-h-dvh grid-rows-[auto_1fr] lg:grid-cols-[minmax(22rem,5fr)_7fr] lg:grid-rows-none">
      <aside className="relative flex flex-col justify-between gap-8 overflow-hidden bg-bottle px-6 py-6 text-leaf sm:px-10 lg:py-10">
        <Link to="/" className="self-start rounded text-leaf">
          <Wordmark />
        </Link>
        <div className="hidden lg:block">
          <p className="mb-8 max-w-[24ch] font-display text-[2.6rem] leading-[1.05] font-bold text-leaf">
            Every message, accounted for.
          </p>
          <Route />
        </div>
        <p className="hidden max-w-[44ch] text-sm text-leaf/70 lg:block">
          msgproxy sends your WhatsApp messages through your numbers, at most once each, and
          tells you where every one of them is.
        </p>
      </aside>
      <main className="flex items-start justify-center px-5 py-10 sm:px-10 lg:items-center">
        <div className="w-full max-w-[26rem]">
          <h1 className="text-[2rem] font-bold">{title}</h1>
          {intro && <div className="mt-2 text-moss">{intro}</div>}
          <div className="mt-7">{children}</div>
          {footer && <div className="mt-8 border-t border-line pt-5 text-[0.95rem]">{footer}</div>}
          <LegalLinks />
        </div>
      </main>
    </div>
  );
}
