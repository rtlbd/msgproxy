import { QueryClientProvider } from "@tanstack/react-query";
import { render } from "@testing-library/react";
import { RouterProvider, createMemoryRouter } from "react-router";
import { api } from "../api/client";
import { makeQueryClient } from "../api/queries";
import { routes } from "../app/App";

/** The whole App at `path`, against whatever fetch the test stubbed. */
export function renderApp(path: string) {
  api.setCsrf(null);
  const queryClient = makeQueryClient();
  const router = createMemoryRouter(routes, { initialEntries: [path] });
  const view = render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  return { ...view, router, queryClient };
}
