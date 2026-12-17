# msgproxy App and Console

Two pages, one build. The **App** (`index.html`) is the dashboard for customers: sign-up, login
with two-factor, account settings, workspaces, members and invitations, and each workspace's
pages, on top of [`/app/v1`](../docs/app-api.md). The **Console** (`console.html`, served at
`/console/`) is for operators, on top of [`/console/v1`](../docs/console-api.md): tenants,
plans, nodes, numbers, messages, webhooks, the audit log, and "view as tenant", which shows the
App's own pages read-only. TypeScript, React, Vite, Tailwind CSS, TanStack Query.

```bash
npm ci
npm run dev        # http://localhost:5173 (the Console: /console/); /app/v1 and /console/v1
                   # go to msgproxy on 127.0.0.1:8080
npm run licenses && npm run typecheck && npm run lint && npm test && npm run build
```

| | |
|---|---|
| `src/api` | The `/app/v1` client (CSRF, errors; `configure` points it elsewhere), its error messages, TanStack Query hooks |
| `src/app` | Routes, the frame (`Shell`, `AuthLayout`) and the pages; `apidocs/` holds the API docs' routes and their examples in curl, Go, Rust and PHP |
| `src/console` | The Console: its client (the App's, pointed at `/console/v1`), routes, frame and pages |
| `src/ui` | Buttons, fields, notices, panels, the dialog, the mark |
| `src/lib` | Tokens from the URL fragment, the invitation kept across sign-up, the API key the docs hold in memory |

Developing against a local msgproxy and deploying behind nginx:
[docs/operations.md](../docs/operations.md#the-app-web).
