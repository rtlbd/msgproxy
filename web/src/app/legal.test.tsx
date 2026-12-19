import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import type { Legal } from "../api/types";
import { apiError, fakeApi } from "../test/http";
import { renderApp } from "../test/render";

const legal: Legal = {
  service: "msgproxy",
  operator: "Rtl Ltd",
  address: "House 1, Road 2, Dhaka",
  contact_email: "privacy@example.com",
  jurisdiction: "Bangladesh",
  session_days: 30,
  deletion_grace_days: 7,
  export_link_hours: 24,
  audit_days: 365,
  events_days: 30,
  emails_days: 30,
  backup_days: 7,
  trial_days: 14,
  payments: ["SSLCommerz", "Stripe"],
  plans: [
    { name: "default", texts_kept_days: null },
    { name: "pro", texts_kept_days: 90 },
  ],
};

/** The cell next to the one that names `what`, in the retention table. */
function keptFor(what: string) {
  const row = screen.getByRole("cell", { name: what }).closest("tr")!;
  return within(row).getAllByRole("cell")[1]!.textContent;
}

describe("the privacy policy", () => {
  it("names the operator and states this deployment's retention, without a login", async () => {
    fakeApi({ "GET /legal": { body: legal } });
    renderApp("/privacy");
    expect(screen.getByRole("heading", { name: "Privacy policy" })).toBeInTheDocument();
    expect((await screen.findAllByText("Rtl Ltd")).length).toBeGreaterThan(0);
    expect(screen.getByRole("link", { name: "privacy@example.com" })).toHaveAttribute("href", "mailto:privacy@example.com");
    expect(keptFor("The texts of your messages")).toBe("default plan: as long as the workspace existspro plan: 90 days");
    expect(keptFor("The audit log")).toBe("365 days");
    expect(keptFor("Backups")).toBe("About 7 days, then overwritten");
    expect(keptFor("A data export you asked for")).toBe("24 hours");
    expect(screen.getByText("SSLCommerz and Stripe.")).toBeInTheDocument();
    expect(screen.getByText(/everything in it is erased 7 days later/)).toBeInTheDocument();
  });

  it("leaves out what this deployment does not do", async () => {
    fakeApi({
      "GET /legal": {
        body: { ...legal, operator: null, address: null, contact_email: null, backup_days: null, trial_days: null, payments: [], audit_days: null },
      },
    });
    renderApp("/privacy");
    expect(await screen.findByText("the operator of msgproxy", { selector: "strong" })).toBeInTheDocument();
    expect(screen.queryByRole("cell", { name: "Backups" })).not.toBeInTheDocument();
    expect(screen.queryByRole("cell", { name: "Invoices and payments" })).not.toBeInTheDocument();
    expect(screen.queryByText(/SSLCommerz/)).not.toBeInTheDocument();
    expect(keptFor("The audit log")).toBe("as long as the workspace exists");
    expect(screen.queryByRole("link", { name: /@/ })).not.toBeInTheDocument();
  });
});

describe("the terms of service", () => {
  it("states the trial, the payment providers and the governing law", async () => {
    fakeApi({ "GET /legal": { body: legal } });
    renderApp("/terms");
    expect(screen.getByRole("heading", { name: "Terms of service" })).toBeInTheDocument();
    expect(await screen.findByText(/A new workspace starts with 14 days free/)).toBeInTheDocument();
    expect(screen.getByText(/through SSLCommerz and Stripe/)).toBeInTheDocument();
    expect(screen.getByText(/governed by the law of Bangladesh/)).toBeInTheDocument();
  });

  it("has no payment section when billing is off", async () => {
    fakeApi({ "GET /legal": { body: { ...legal, trial_days: null, payments: [], jurisdiction: null } } });
    renderApp("/terms");
    expect(await screen.findByText(/the country where the operator is established/)).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Plans and payment" })).not.toBeInTheDocument();
  });

  it("is linked from the signup form, and links on to the privacy policy", async () => {
    fakeApi({ "GET /me": apiError(401, "not_logged_in"), "GET /legal": { body: legal } });
    const user = userEvent.setup();
    renderApp("/signup");
    expect(await screen.findByText(/By creating an account you accept the/)).toBeInTheDocument();
    await user.click(screen.getAllByRole("link", { name: "Terms of service" })[0]!);
    await user.click(await screen.findByRole("link", { name: "privacy policy" }));
    expect(await screen.findByRole("heading", { name: "Privacy policy" })).toBeInTheDocument();
  });
});
