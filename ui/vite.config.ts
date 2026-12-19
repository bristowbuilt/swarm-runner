import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const hub = "http://127.0.0.1:7742";

export default defineConfig({
  base: "/",
  plugins: [react()],
  server: {
    proxy: {
      "/api": hub,
      "/health": hub,
      "/auth": hub,
      "/ws": { target: "ws://127.0.0.1:7742", ws: true },
    },
  },
  build: { outDir: "dist", emptyOutDir: true },
});
