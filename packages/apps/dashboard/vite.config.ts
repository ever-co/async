import { defineConfig } from "vite";
import solid from "vite-plugin-solid";

// Dev server proxies API + health probes to the local `everasync serve` (port 8100).
export default defineConfig({
  plugins: [solid()],
  server: {
    proxy: {
      "/api": "http://localhost:8100",
      "/healthz": "http://localhost:8100",
    },
  },
  build: { outDir: "dist" },
});
