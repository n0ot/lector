"""Check Lector's application-facing terminfo with the container's ncurses."""
import ctypes
from ctypes.util import find_library

# Use ncurses' typed parameter API, as tmux does for Hls.
term = ctypes.CDLL(find_library("tinfo"))
term.setupterm.argtypes = [ctypes.c_char_p, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
term.tigetflag.argtypes = term.tigetnum.argtypes = term.tigetstr.argtypes = [ctypes.c_char_p]
term.tigetstr.restype = term.tiparm_s.restype = ctypes.c_void_p
term.tiparm_s.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]

assert term.setupterm(b"xterm-256color", 1, None) == 0
assert term.tigetflag(b"Tc") == 1
assert term.tigetnum(b"colors") == 256


def expand(name, *parameters):
    capability = term.tigetstr(name)
    assert capability not in (None, ctypes.c_void_p(-1).value), name
    string_mask = sum(1 << i for i, value in enumerate(parameters) if isinstance(value, bytes))
    output = term.tiparm_s(len(parameters), string_mask, capability, *parameters)
    assert output is not None, name
    return ctypes.string_at(output)


assert expand(b"setaf", 42) == b"\x1b[38;5;42m"
assert expand(b"Sync", 1) == b"\x1b[?2026h"
assert expand(b"Sync", 2) == b"\x1b[?2026l"
assert expand(b"Spb", 1, 42) == b"\x1b]9;4;1;42\x1b\\"
assert expand(b"Hls", b"link", b"https://example.org") == b"\x1b]8;id=link;https://example.org\x1b\\"
assert expand(b"Hls", b"", b"https://example.org") == b"\x1b]8;;https://example.org\x1b\\"
assert expand(b"Hls", b"", b"") == b"\x1b]8;;\x1b\\"
