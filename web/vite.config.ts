/// <reference types="vitest/config" />
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

// The dev server sends /app/v1 to msgproxy (cargo run, :8080), so the App and its API share
// one origin as they do behind nginx. Set app.url = "http://localhost:5173" in the dev config:
// msgproxy refuses changes whose Origin is not app.url.
const backend = process.env.MSGPROXY_URL ?? "http://127.0.0.1:8080";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  server: {
    port: 5173,
    strictPort: true,
    proxy: { "/app/v1": { target: backend, changeOrigin: false } },
  },
  preview: {
    port: 4173,
    proxy: { "/app/v1": { target: backend, changeOrigin: false } },
  },
  build: { outDir: "dist", sourcemap: true },
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["src/test/setup.ts"],
    css: false,
  },
});
