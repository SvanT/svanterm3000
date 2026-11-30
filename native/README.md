# svanterm (native)

The native rewrite: Win32 window, CPU rendering presented with GDI, the
libghostty-vt terminal core, and a built-in SSH client (russh). All windows
share one SSH connection.

## Prerequisites

- Rust: `winget install Rustlang.Rustup` (then open a new terminal)
- Visual Studio Build Tools with the C++ workload (the MSVC linker)
- `config.json`: the same file the Electron app reads, at the repo root (or
  one in `native\`):

  ```json
  { "sshHost": "user@host", "forwardPorts": [3000], "reverseForwardPorts": [9222] }
  ```

## Build and install

Run `build.cmd`. It:

1. fetches libghostty-vt (the official Windows build, checked against a
   pinned SHA-256) into `vendor\` if it's missing;
2. builds the release binary;
3. stages it with `ghostty-vt.dll` and your `config.json`;
4. runs `svanterm.exe --startup-check` (config, fonts, libghostty-vt; no
   window, no connection);
5. only then installs it at `bin\release\svanterm.exe`.

That is the copy to use day to day (pin it to the taskbar). Experiments run
from `target\` and never touch it. Close svanterm before building: a running
installed copy is never stopped, and the build refuses instead. The two
previous builds are kept under `bin\previous-build-*`; older ones are
removed.

## Test

`test.cmd` (or `cargo test --release`) runs the unit tests: known_hosts
matching and URL detection.

For trying a build against the server without touching a real tmux session:

```
target\release\svanterm.exe --exec "sh /tmp/some-test.sh" --title SVTEST-x
```

`--exec` runs that command instead of a login shell, and `--title` gives the
window a unique title for test tools.
