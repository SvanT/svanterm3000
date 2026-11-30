import { execFileSync } from "child_process";
import { rm } from "fs/promises";
import path from "path";
import { MakerSquirrel } from "@electron-forge/maker-squirrel";
import { VitePlugin } from "@electron-forge/plugin-vite";
import type { ForgeConfig } from "@electron-forge/shared-types";

// Only include files that are needed in the final package
const allowedPaths = [
  /^\/\.vite/, // Built app bundles
  /^\/assets/, // Icons
  /^\/node_modules/, // Runtime dependencies Vite leaves external (ssh2)
  /^\/package\.json$/, // Required by Electron
  /^\/config\.json$/, // SSH configuration
];

// Exclude unnecessary files even from allowed paths
const excludedPaths = [
  /^\/node_modules\/\.vite/, // Vite's dev dependency cache (3MB)
  /^\/node_modules\/.*\.map$/, // Source maps from npm packages (5MB)
  // ssh2's optional native parts (it loads each in a try/catch): its crypto
  // binding is built for Node, not Electron, so it never loads there, and
  // cpu-features (12MB) only orders ciphers, which src/ssh.ts sets itself.
  // nan and buildcheck are only needed to build those.
  /^\/node_modules\/ssh2\/lib\/protocol\/crypto\/(build|src)(\/|$)/,
  /^\/node_modules\/(cpu-features|nan|buildcheck)(\/|$)/,
];

// Remove what the packaged app doesn't need at runtime.
async function cleanupBuildArtifacts(appPath: string) {
  await rm(path.join(appPath, "node_modules/@xterm"), { recursive: true, force: true }); // Bundled by Vite
}

const config: ForgeConfig = {
  // No native modules to rebuild for Electron: ssh2 runs on its JavaScript
  // fallbacks (its optional native parts are left out, see excludedPaths),
  // so packaging needs no C++ toolchain.
  rebuildConfig: { onlyModules: [] },
  packagerConfig: {
    icon: path.join(__dirname, "assets", "icon.ico"),
    ignore: (filePath: string) => {
      // Don't ignore the root
      if (filePath === "") return false;
      // Exclude specific paths
      if (excludedPaths.some((pattern) => pattern.test(filePath))) return true;
      // Include files matching allowed paths
      return !allowedPaths.some((pattern) => pattern.test(filePath));
    },
  },
  makers: [
    new MakerSquirrel({
      iconUrl:
        "https://raw.githubusercontent.com/SvanT/svanterm3000/master/assets/icon.ico",
      setupIcon: path.join(__dirname, "assets", "icon.ico"),
    }),
  ],
  plugins: [
    new VitePlugin({
      // `build` can specify multiple entry builds, which can be Main process, Preload scripts, Worker process, etc.
      // If you are familiar with Vite configuration, it will look really familiar.
      build: [
        {
          // `entry` is just an alias for `build.lib.entry` in the corresponding file of `config`.
          entry: "src/main.ts",
          config: "vite.main.config.ts",
          target: "main",
        },
        {
          entry: "src/preload.ts",
          config: "vite.preload.config.ts",
          target: "preload",
        },
      ],
      renderer: [
        {
          name: "main_window",
          config: "vite.renderer.config.ts",
        },
      ],
    }),
  ],
  hooks: {
    // Refuse to package (and so to make) a broken build:
    // - the project must type-check (tsrs, same as `yarn typecheck`);
    // - the xterm.js performance overrides in src/xtermPerf.ts must all
    //   apply to the installed xterm.js and behave exactly like stock, so an
    //   xterm.js upgrade that changes its internals fails here instead of
    //   silently shipping without them.
    // - the built-in SSH client must match known_hosts entries like OpenSSH.
    prePackage: async () => {
      execFileSync(
        process.execPath,
        // tsrs's package "exports" don't expose bin/, so use the path.
        [path.join(__dirname, "node_modules", "tsrs", "bin", "tsrs"), "--noEmit", "-p", "."],
        { cwd: __dirname, stdio: "inherit" },
      );
      execFileSync(
        process.execPath,
        ["--disable-warning=MODULE_TYPELESS_PACKAGE_JSON", "--test", "test/xtermPerf.test.mts", "test/ssh.test.mts"],
        { cwd: __dirname, stdio: "inherit" },
      );
    },
    postPackage: async (_config, options) => {
      const appPath = path.join(options.outputPaths[0], "resources", "app");
      await cleanupBuildArtifacts(appPath);
    },
  },
};

export default config;
