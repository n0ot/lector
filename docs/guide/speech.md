# Speech

Lector speaks through your system's text-to-speech out of the box. This page
covers how to control speech, tune the voice, and use a different speech
server.

## Sound cues

Lector plays short cues at review cursor boundaries and when inspecting a
blank character or blank line. With spoken feedback, Lector says “blank” in both cases.
Direction cues play over the spoken readback when the command
also reads text. At the top or bottom of a blank line, or the left or right edge on a blank
character, a compatible host plays the boundary and blank cues together. Lector identifies an OSC 8
hyperlink when review navigation enters it from either direction. Moving through
characters, words, or a soft wrap within that link continues reading its text.
Stepping out of a link by character or word plays a lower version of the link sound,
or says “out of link” with spoken feedback. Whole-line reads announce link
entries only. Explicitly reading linked text also identifies the link.
Set `lector.o.tones = false` to use
spoken labels for boundaries, blanks, and links. Reading `lector.o.tones` returns
true only when tones are enabled and the active speech host supports them.

The bundled speech host plays cues through AVFoundation on macOS 13 or later.
On Windows, use NVDA 2024.1 or later with a version 2 or newer NVDA Controller
Client DLL matching the architecture of `lector-tts.exe`. Put the DLL beside
the executable and start NVDA before launching the host. Older controllers
use spoken labels. If a link starts partway through a word, the NVDA backend
finishes that word and says “link” to preserve its pronunciation.

When you connect remotely, the cues play on the machine running the speech
host. The NVDA backend plays cues through the Windows default
audio output. If you selected another output device in NVDA, choose that same
device as the Windows default to hear speech and cues together.

## Controlling speech

- `M-x` pauses or resumes speech. Typing pauses it too.
- Pausing keeps everything that was waiting to be spoken. When you resume,
  Lector continues from the word it stopped on, or from the start of that
  utterance if the speech engine cannot resume mid-sentence.
- Cancelling throws away the current speech and everything queued behind it.
  It has no default key. Bind `lector.cancel_speaking` if you want one (see
  [Scripting](scripting.md#key-bindings)).
- `M-'` turns automatic reading of new terminal output off or on.
- `M-g` chooses whether speech stops when the terminal loses focus.

## Rate, pitch, volume, and voice

Press `M--` to slow speech down or `M-=` to speed it up. Each press changes
the rate by five percentage points within 0–100 and speaks the resulting
percentage at that speed. The change applies to the current session. To
rebind these commands, use `lector.decrease_speech_rate` and
`lector.increase_speech_rate` in [your key bindings](scripting.md#key-bindings).

Set these in your [configuration file](configuration.md):

```lua
lector.o.speech.rate = 65      -- 0 is slowest, 50 is normal, 100 is fastest
lector.o.speech.pitch = 1.0
lector.o.speech.volume = 0.8
lector.o.speech.voice = "voice-id"
```

- **Rate** always runs from 0 to 100, whatever speech engine you use.
- **Pitch** and **volume** use whatever range the speech engine itself uses.
- **Voice** takes a voice ID. To see the IDs, run
  `lector tts --backend av-foundation --list-voices` with your backend's
  name (see [below](#choosing-a-speech-engine)), or print them from the
  [Lua REPL](scripting.md#lua-repl):

  ```lua
  for _, v in ipairs(lector.o.speech.voices or {}) do
    print(v.id, v.name, v.language, v.gender)
  end
  ```

Lector applies a configured voice before the first announcement. The speech
worker then loads voice metadata during quiet periods. After startup or a
speech-server change, `speech.voices` and `speech.voice` can briefly be `nil`
while the worker fills the cache. To change voices interactively on a server
that lists voices, wait for the list to load.

Not every engine supports every setting. If the engine cannot report a
setting, reading it gives `nil`. Assigning a setting the engine does not
support, a rate outside 0 to 100, or an unknown voice raises an error and
leaves the old value in place.

> **Upgrading from an older Lector?** Rate used to be in the speech engine's
> own units. An old value such as `1.0` is still accepted, but now means
> "almost the slowest". Pick a new value between 0 and 100.

### Pauses between paragraphs

Lector leaves a short silence between paragraphs:

```lua
lector.o.speech.paragraph_pause_ms = 100  -- the default; 0 means no pause
```

## Choosing a speech engine

Lector's built-in speech server supports several engines ("backends"), such as
AVFoundation on macOS, Speech Dispatcher on Linux, and NVDA on Windows. It
picks the first one available. To see and choose:

```bash
lector tts --list-backends
lector tts --backend av-foundation --list-voices
```

To use a specific backend, start the speech server yourself with the options
you want:

```lua
lector.o.speech.server = {
  program = "lector",
  args = { "tts", "--backend", "speech-dispatcher" },
}
```

`program` is run directly with exactly the arguments in `args`. No shell is
involved, so there is no quoting to worry about.

`lector.o.speech.server` is read once, at startup. The default value is
`"native"`, which means the built-in server with automatic backend selection.

## Speech from another machine

The speech server talks to Lector over standard input and output, so it can
run anywhere you can pipe to. A common setup is running Lector on a Linux
server while speaking on your Mac or Windows machine.

On machines that run Lector, the same speech server is available as
`lector tts`. Use the standalone `lector-tts` server on a speech host where
you cannot build Lector, such as Windows. Install it explicitly there with
Cargo.

```bash
cargo install --locked lector-tts
```

Then point Lector at it, for example over SSH:

```lua
lector.o.speech.server = {
  program = "ssh",
  args = { "my-mac", "lector-tts", "--backend", "av-foundation" },
}
```

Setting up SSH, including authentication and reconnecting, is up to you.

## Switching servers while running

From the [Lua REPL](scripting.md#lua-repl) or a hook, you can switch speech
servers without restarting:

```lua
lector.api.set_speech("native")
lector.api.set_speech({
  program = "/opt/speech/bin/other-server",
  args = { "--voice", "Samantha" },
})
```

The call returns immediately. Lector keeps using the old server until the new
one is ready. If the new one fails to start, the old one stays, and Lector
shows an error.

## Writing your own speech server

Any program that speaks the
[speech-host protocol](../protocols/speech-host.md) can be a speech server.

## If speech stops working

See [Troubleshooting](troubleshooting.md#nothing-is-spoken).


## Program status

Apps that report their status using OSC 7501 can announce when they need
attention or finish. Lector uses short messages such as “Codex needs attention”
and “Codex is done.” When the terminal is unfocused, these announcements play with
auto-read on or off. While the terminal has focus, the current pane announces
these updates only with auto-read off. Background panes in a supported tmux
session can announce them either way.

With OSC 133 shell integration, Lector also says “ready” when a nonblank
command finishes and the shell marks the next prompt ready for input. This
uses the same focus rules and tone as program status. An initial prompt,
a redraw, or pressing Enter on an empty line stays quiet. Shells must mark
editable input (B), command execution (C), and completion (D) for this cue.

Set `lector.o.program_status_announcements = false` to silence both the
announcement and its tone. The tone plays through a compatible speech host.
If Lector is already reading, a compatible host plays the tone immediately and
Lector queues the words. When idle, Lector speaks the announcement with its tone.
Set `lector.o.tones = false` for speech alone. Hosts without program status
cue support still speak the same announcement.
