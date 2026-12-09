# Clipboard

Lector has its own clipboard history and can also use your system clipboard.

## Copy and paste

1. Move the review cursor to the start of the text and press `F5` to set a
   mark.
2. Move the review cursor to the end of the text and press `F6` to copy.
3. Press `F7` to paste.

Inside [Review](review.md) you can also copy with vi-style commands such as
`yy` and `yiw`.

| Key | Action |
| --- | --- |
| `F5` | Set a mark |
| `F6` | Copy from the mark to the review cursor |
| `F7` | Paste |
| `M-c` | Say what is on the clipboard |
| `M-[` / `M-]` | Select the previous or next history entry |

## Two clipboards

Lector calls each clipboard a *register*, as vi does.

| Register | What it is |
| --- | --- |
| `"` | Lector's own history of the last ten copies. This is the default. |
| `+` | Your system clipboard. |

`F6`, `F7`, and `M-c` use the default register. To make the system clipboard
the default, add this to your [configuration](configuration.md):

```lua
lector.o.clipboard.default_register = "+"
```

In Review, you can choose a register for a single copy by typing it first:
`"+yy` copies the line to the system clipboard.

## Working over SSH

When Lector runs on a remote machine, it cannot reach your local system
clipboard directly. Ask it to copy through your terminal instead:

```lua
lector.o.clipboard.system_provider = "osc52"
```

This uses the OSC 52 terminal feature, which most modern terminals support.
It is write-only: you can copy to the system clipboard, but Lector cannot paste
from it or read it aloud. Lector tells you when you try.

The default provider, `"native"`, works on macOS, Windows, Wayland, and X11.

## Applications and the clipboard

When the foreground terminal application copies text using OSC 52, Lector
selects the new entry in its clipboard history and says "application clipboard
updated." During repeated writes, Lector limits how often it speaks and keeps
selecting the latest entry. OSC 52 writes from applications update only
Lector's history. By default, an application that asks to read the clipboard
gets an empty answer.

## Pasting control characters

Lector asks for confirmation before it sends text containing line breaks,
tabs, Escape, or other control characters to an application. Press Enter
to paste or Escape to cancel and keep the clipboard entry. To read the
warning with [Review](review.md), press `M-r` and use the usual navigation
keys. Press `q` to return to the pending confirmation. Only confirm when
you trust the text and want the application to receive it. A line break
can submit a command immediately, especially when the application does not
use bracketed paste.

When an application uses bracketed paste, Lector accepts line breaks and
tabs after confirmation. It rejects Escape and other control characters
because the protocol cannot reliably carry them as literal text. Lector
announces when it cannot paste the text exactly. These rules apply to both
clipboard registers and to paste events sent by your terminal. Lector requests
paste framing from your terminal so it can distinguish pasted text from key
presses, even when the application uses ordinary input.

## From Lua

You can read and change both clipboards from your configuration. See
[Scripting](scripting.md#clipboard).
