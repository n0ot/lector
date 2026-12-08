# Lector

Lector is a screen reader for the terminal. It speaks new output as it
appears, and lets you go back and read anything on screen without disturbing
the program you are running.

## What you get

- **Live reading.** New terminal output is spoken as it arrives.
- **Review.** Read by line, word, or character, search, and copy text, all
  without moving the application's cursor.
- **Table navigation.** Move through terminal tables cell by cell, with row and
  column headers.
- **Clipboard history.** Keep the last ten things you copied and paste any of
  them.
- **tmux support.** Each pane of a `tmux -CC` session gets its own reading and
  review state.
- **Lua configuration.** Change options, rebind keys, and script your own
  commands.

## Install

Homebrew installs the latest stable Lector binary. To build the current
development version from source, install with `--HEAD`.

```sh
brew install n0ot/tap/lector
brew install --HEAD n0ot/tap/lector
```

Download a binary archive from [GitHub Releases](https://github.com/n0ot/lector/releases),
verify it against the release's `SHA256SUMS` file, then extract it and put
`lector` on your `PATH`. Choose `aarch64` for ARM64 (including Apple
Silicon) or `x86_64` for Intel and AMD. On Linux, choose `gnu` for a
compatible glibc system or `musl` for a statically linked build.

With the [GitHub CLI](https://cli.github.com), you can verify the build
provenance of a downloaded archive or an installed `lector` binary (including
Homebrew installs):

```sh
gh attestation verify lector-<target>.tar.gz --repo n0ot/lector
gh attestation verify "$(command -v lector)" --repo n0ot/lector
```

To build from source, you need:

- [Rust](https://rustup.rs) 1.100 or newer, using rustup or Alpine's `rust` and `cargo` packages
- `curl` and `tar`
- On Linux, a C compiler (`build-essential` on Debian and Ubuntu,
  `build-base` on Alpine)
- On macOS, the Xcode command line tools (`xcode-select --install`)

Install the latest release from crates.io with `cargo install --locked lector`.
To install from a checkout instead, run the following.

```bash
git clone https://github.com/n0ot/lector.git
cd lector
cargo install --locked --path .
```

This puts `lector` in `~/.cargo/bin`, which rustup adds to your `PATH`. The
first build downloads Lector's terminal engine and takes a few minutes.

To update from crates.io, run the registry install command again. For a
checkout, run `git pull` and repeat the checkout install command.

Lector runs on macOS and Linux, including glibc distributions and Alpine.
Ordinary Cargo commands use the host platform and dynamically link its C
runtime. No setup script or custom environment is required. The
[build guide](docs/internals/building.md) covers optional static Linux builds,
supported platforms, offline builds, and build problems.

## Run

```bash
lector
```

Lector starts the shell named by your `SHELL` environment variable. To use a
different one:

```bash
lector --shell /bin/zsh
```

Exit your shell to leave Lector.

## Your first five minutes

In key names, `M-` means Alt (Option on a Mac) and `C-` means Control.

| Key | What it does |
| --- | --- |
| `F1` | Toggle help mode. While it is on, press any key to hear what it does. |
| `M-x` | Pause or resume speech. |
| `M-i` | Read the current line. `M-u` and `M-o` read the previous and next line. |
| `M-r` | Open Review to read, search, and copy earlier output. Press `q` to leave. |
| `M-'` | Turn automatic reading off or on. |
| `M-?` | Browse every key binding. |

Typing also pauses speech, so you never have to wait for Lector to finish.

## Documentation

**Using Lector**

- [Keys](docs/guide/keys.md): every default key binding.
- [Review](docs/guide/review.md): read, search, and copy earlier output.
- [Tables](docs/guide/tables.md): navigate tabular output.
- [Clipboard](docs/guide/clipboard.md): copy, paste, and clipboard history.
- [Speech](docs/guide/speech.md): voices, rate, and speech servers.
- [tmux](docs/guide/tmux.md): use Lector with `tmux -CC`.
- [Configuration](docs/guide/configuration.md): the config file and its options.
- [Scripting](docs/guide/scripting.md): key bindings, hooks, and automation in Lua.
- [Troubleshooting](docs/guide/troubleshooting.md): fixes for common problems.

**Building on Lector**

- [Speech-host protocol](docs/protocols/speech-host.md): write your own speech
  server.
- [Application accessibility protocol](docs/protocols/application-accessibility.md):
  let your terminal application tell Lector what to say.

**Working on Lector**

- [Contributing](CONTRIBUTING.md): set up, test, and submit changes.
- [Internals](docs/README.md#internals): architecture and design notes.

## License

Lector is released under the [MIT License](LICENSE).
