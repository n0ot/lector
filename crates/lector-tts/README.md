# lector-tts

This crate contains two things:

- a cross-platform text-to-speech library, available in Rust as `tts`; and
- `lector-tts`, a small speech server that
  [Lector](https://github.com/n0ot/lector) talks to over standard input and
  output.

## The speech server

You only need `lector-tts` when speech runs on a different machine from
Lector. Lector itself includes the same server as `lector tts`.

On Windows, you can download `lector-tts-x86_64-pc-windows-msvc.zip` from
[GitHub Releases](https://github.com/n0ot/lector/releases), or install the
standalone server from crates.io:

```shell
cargo install --locked lector-tts
```

See what is available and choose:

```shell
lector-tts --list-backends
lector-tts --backend av-foundation --list-voices
lector-tts --backend av-foundation --voice VOICE_ID
```

Without a listing option, the server speaks the
[speech-host protocol](https://github.com/n0ot/lector/blob/master/docs/protocols/speech-host.md)
on stdin and stdout. `--backend auto`, the default, picks the first available
engine.

To connect Lector to it, including over SSH, see the
[speech guide](https://github.com/n0ot/lector/blob/master/docs/guide/speech.md#speech-from-another-machine).

### NVDA

The NVDA backend needs the NVDA controller-client DLL to be loadable. NVDA
may start or stop while the server keeps running. Anything spoken while NVDA
is absent is dropped, not saved for later. NVDA manages its own voice and
rate, so the server does not offer controls for them.

## Rust library (`tts`)

The underlying library is vendored from
[`tts-rs`](https://github.com/ndarilek/tts-rs) (exact provenance is recorded
in [`UPSTREAM.md`](https://github.com/n0ot/lector/blob/master/crates/lector-tts/UPSTREAM.md)).
The notes below describe the library's platform backends.

### Supported backends

* Windows
  * NVDA via the [NVDA Controller Client](https://github.com/nvaccess/nvda/tree/master/extras/controllerClient) (requires shipping `nvdaControllerClient.dll` with your application)
  * Screen readers/SAPI via Tolk (requires `tolk` Cargo feature)
  * WinRT
  * Orator (built-in statically linked synthesizer; select with `--backend orator`)
* Linux
  * Orca
  * [Speech Dispatcher](https://freebsoft.org/speechd)
  * Orator (built-in statically linked synthesizer; plays over PulseAudio/PipeWire, select with `--backend orator`)
* macOS/iOS/tvOS/watchOS/visionOS via AVFoundation (macOS 10.14 and above) and Orator (macOS)
* Android
* WebAssembly

### Android

Plug-and-play like the other platforms — no Java sources, Gradle plugin, or manifest entries in your
app — given two things:

* **`minSdkVersion` 26 or above.** The `UtteranceProgressListener` subclass Android callbacks need
  ships as an embedded dex, loaded with `InMemoryDexClassLoader`.
* **A `Context` supplied before the first `Tts`**, one of two ways. [`ndk-context`] is consulted by
  default; [`android-activity`] publishes there for you, including by way of `winit` or a game
  engine. Or call `tts::android::set_context` with a `JavaVM` and `Context` of your choosing — it
  takes precedence over `ndk-context` and is the right entry point when the process outlives its
  `Activity` or never has one, such as speech from a foreground service: `ndk-context`'s slot is
  typically owned by the `Activity`'s glue and released when it's destroyed, while `set_context`
  holds its own reference for as long as backends need it. Either way the supplied context is traded
  for its application context, so no `Activity` is pinned.

Nothing here waits for the engine. Android reports it ready on the app's Java main thread, so a
backend that blocked for that would deadlock any app whose main thread is itself waiting on the
caller — which is every `NativeActivity` app, since [`android-activity`] holds the main thread until
the event loop acknowledges each lifecycle callback. `Tts::default()` therefore returns as soon as
the engine has been *asked* to connect, and anything spoken before it answers is queued and replayed
in order. The one exception is `synthesize`, which returns audio and so has to wait for it; call
that off your event-loop thread.

See _examples/android\_hello\_world.rs_, built with [`cargo-apk`]:

```shell
cargo apk run --example android_hello_world
adb logcat -s tts
```

Editing _android/Bridge.java_ needs a JDK and `ANDROID_HOME`; _build.rs_ rebuilds the checked-in dex
from it.

[`ndk-context`]: https://crates.io/crates/ndk-context
[`android-activity`]: https://crates.io/crates/android-activity
[`cargo-apk`]: https://crates.io/crates/cargo-apk
