import { defineConfig } from "vite";

// https://vitejs.dev/config
export default defineConfig({
  build: {
    rollupOptions: {
      // ssh2 tries to load optional native modules (a crypto binding,
      // cpu-features) through relative paths, so it must not be bundled:
      // leave it as a runtime require of the installed package.
      external: ["ssh2"],
    },
  },
});
