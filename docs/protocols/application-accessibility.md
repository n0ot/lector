# Application accessibility protocol

A full-screen terminal application usually knows more about what just
happened than a screen reader can work out from changed cells. This protocol
lets an application tell Lector what to say, and ask Lector to stay quiet
while it does.

It is optional. An application that sends nothing gets Lector's normal
automatic reading, cursor tracking, and deletion announcements.

## Negotiating a session

Messages are seven-bit Application Program Command (APC) sequences.

```text
ESC _ Lector;A11y;1;<payload> ESC \
```

1. Send `query;<id>`, where the ID is 1 to 32 ASCII digits.
2. Read the complete capability reply from the PTY. The payload is
   `capabilities;<id>;cue=blank;link=1;inline=link;token=<token>` in the same
   APC envelope. Match the ID to the query. Lector issues a random 128-bit
   token encoded as 32 lowercase hexadecimal digits.
3. Send `<token>;enable`, then prefix every policy or speech command with
   the same token and a semicolon. For example, send
   `<token>;set;auto=0;cursor=1` to suppress automatic reading while retaining
   cursor tracking.

A query by itself leaves ordinary reading in effect. If the reply or token
is missing, the producer continues without semantic output.

Send the query after initializing the screen you intend to use. Repeated
queries within the same context return the same token, and repeating
`enable` does not change the current policy. A query superseded by a reset
or screen switch in the same output batch may have no reply. If the response
times out, the producer can query again.

## Message format

After the `<token>;` prefix, Lector accepts `set;auto=<0|1>;cursor=<0|1>`,
`say;<hex>`, `line;indent=<0..65535>;<hex>`, and `end`. The hexadecimal
encoding represents UTF-8 speech text. The capability fields also advertise
these commands and parameters.

- `cue;blank;<hex>` plays the blank tone or speaks the decoded fallback.
  An empty fallback makes the request silent when tones are unavailable.
  To report indentation as part of a semantic line, send
  `cue;blank;indent=<0..65535>;<hex>`.
- `say-link;<hex>` reads the decoded text with a link indication at its
  first spoken word. Lector uses spoken link feedback when applicable.

The `inline=link` capability also allows `say;links=<ranges>;<hex>` and
`line;indent=<columns>;links=<ranges>;<hex>`. Each range is a half-open UTF-8
byte span written as `start-end`. Send up to 32 nonempty spans in ascending
order, separated by commas. Spans may touch and must not overlap. Lector
indicates each link at its first spoken text and applies spoken feedback
when tones are unavailable. Producers use ordinary `say` and `line` with
receivers that omit this capability.

Capabilities describe the commands the receiver accepts. Lector applies the
user's tone preference and active speech host support at playback time.

### Limits

| Limit | Value |
| --- | --- |
| Speech text per message | 2,000 UTF-8 bytes, no control characters |
| Queued speech per view | 32 entries and 32 KiB |
| Whole sequence | 4 KiB |

A message that is invalid in any way has no effect. That includes invalid
UTF-8 or hexadecimal, an unknown version or command, duplicate or missing
settings, and incomplete or truncated strings.

## How Lector applies messages

**Messages belong to one view.** Policy and speech are stored on the exact
terminal view that received the message. In tmux control mode that means the
pane. Speech from a hidden or inactive pane is discarded. It is never played
later when you switch to that pane.

**Messages take effect with the screen.** Policy is published with the same
[presentation receipt](../internals/reading-model.md#live-and-presented-models)
as the view's cells. A render that is merged, dropped, or delayed cannot
apply policy from the wrong moment.

**Suppression is fine-grained.** Automatic reading and cursor tracking are
suppressed independently. Suppressing cursor tracking also suppresses pending
Backspace and Delete announcements.

**Requested speech and cues share the same policy.** Lector applies the user's
speech and tone settings to application feedback.

## User control and security boundary

When an application first enables a session in an active, focused view, Lector
speaks "application accessibility enabled." The user can toggle mute for that
view at any time (default `M-A`; see [Keys](../guide/keys.md#speech-and-reading)):

- While muted, Lector uses ordinary automatic reading and cursor tracking,
  keeps tracking the app's policy updates, and discards its semantic speech
  and cues.
- Resuming applies the current policy immediately. The toggle sends nothing to
  the application.
- Without an activated session, Lector says "application accessibility
  unavailable."

The token protects against passive control sequences embedded in displayed
files, logs, or other content. It provides no executable identity. An
interactive program, shell, or remote peer that can read terminal replies
can obtain the token and negotiate.

- Requested speech counts as automatic reading. If the user has turned
  automatic reading off, it is not spoken.
- While the terminal does not have focus, new requested speech is dropped.
  The user still hears the first activation notice on returning to that view.
- The user's stop-on-focus-loss setting still decides whether speech already
  in progress is interrupted.

## When a token expires

Lector clears application policy, discards pending semantic speech, and
invalidates the token in these cases.

- The application sends `<token>;end`.
- The terminal switches between the primary and alternate screen.
- A full reset (`RIS`, `ESC c`) or soft reset (`DECSTR`, `CSI ! p`) occurs.
- The pane is replaced or resynchronized.
- The view closes.

Each of these transitions also ends the local mute. A later application
must negotiate its own session before the toggle is available again.

Redrawing, resetting attributes (`CSI 0 m`), erasing the display (`CSI 2 J`),
moving the cursor, and changing ordinary modes keep the current token.
