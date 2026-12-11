/// <reference types="vitest/config" />
import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

// The dev server sends /app/v1 and /console/v1 to msgproxy (cargo run, :8080), so the pages and
// their API share one origin as they do behind nginx. Set app.url = "http://localhost:5173" in
// the dev config: msgproxy refuses changes whose Origin is not app.url (or console.url).
const backend = process.env.MSGPROXY_URL ?? "http://127.0.0.1:8080";
const proxy = {
  "/app/v1": { target: backend, changeOrigin: false },
  "/console/v1": { target: backend, changeOrigin: false },
  // Billing's callbacks (SSLCommerz, Stripe), as nginx/app.conf passes them on.
  "/billing": { target: backend, changeOrigin: false },
};

// Two pages, one build: the App (index.html) and the operator Console (console.html), served
// at /console/… as nginx/console.conf does in production.
function consolePages(): Plugin {
  const rewrite = (url: string | undefined) =>
    url && /^\/console(\/(?!v1\/)|$|\?)/.test(url) ? "/console.html" : url;
  return {
    name: "msgproxy-console-pages",
    configureServer(server) {
      server.middlewares.use((req, _res, next) => {
        req.url = rewrite(req.url);
        next();
      });
    },
    configurePreviewServer(server) {
      server.middlewares.use((req, _res, next) => {
        req.url = rewrite(req.url);
        next();
      });
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), consolePages()],
  server: { port: 5173, strictPort: true, proxy },
  preview: { port: 4173, proxy },
  build: {
    outDir: "dist",
    sourcemap: true,
    rollupOptions: { input: { app: "index.html", console: "console.html" } },
  },
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["src/test/setup.ts"],
    css: false,
  },
});
