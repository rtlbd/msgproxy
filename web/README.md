# msgproxy App

The dashboard's front end for customers: sign-up, login with two-factor, account settings,
workspaces, members and invitations, on top of [`/app/v1`](../docs/app-api.md).
TypeScript, React, Vite, Tailwind CSS, TanStack Query.

```bash
npm ci
npm run dev        # http://localhost:5173; /app/v1 goes to msgproxy on 127.0.0.1:8080
npm run licenses && npm run typecheck && npm run lint && npm test && npm run build
```

| | |
|---|---|
| `src/api` | The `/app/v1` client (CSRF, errors), its error messages, TanStack Query hooks |
| `src/app` | Routes, the frame (`Shell`, `AuthLayout`) and the pages |
| `src/ui` | Buttons, fields, notices, panels, the dialog, the mark |
| `src/lib` | Tokens from the URL fragment, the invitation kept across sign-up |

Developing against a local msgproxy and deploying behind nginx:
[docs/operations.md](../docs/operations.md#the-app-web).
