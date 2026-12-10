import { svelte } from "@sveltejs/vite-plugin-svelte";
import { defineConfig } from "vitest/config";

export default defineConfig({
  // Relative asset URLs: the built SPA works from any directory or URL prefix (/p/<profile>/).
  base: "./",
  plugins: [svelte()],
  build: { outDir: "dist", emptyOutDir: true, target: "es2024" },
  test: { environment: "jsdom", include: ["tests/**/*.test.ts"] },
});
