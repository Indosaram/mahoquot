import path from "node:path";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { viteSingleFile } from "vite-plugin-singlefile";

// Second pass of `bun run build`: the notch and tray windows load this artifact
// instead of parsing the whole console. Provider logos stay separate files: only
// Tauri serves this page, and as data URIs they outweigh the app code. Their
// names carry no hash because the output is checked in and never emptied.
export default defineConfig({
  plugins: [react(), viteSingleFile({ useRecommendedBuildConfig: false })],
  base: "./",
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  build: {
    outDir: "../ui",
    emptyOutDir: false,
    assetsInlineLimit: 0,
    cssCodeSplit: false,
    cssMinify: true,
    minify: true,
    modulePreload: { polyfill: false },
    rollupOptions: {
      input: path.resolve(__dirname, "surface.html"),
      output: {
        // Beside the page it is inlined into, so logo URLs resolve from there.
        entryFileNames: "[name].js",
        assetFileNames: "provider-logos/[name][extname]",
      },
    },
  },
});
