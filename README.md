# nook

A minimal BSP tiling window manager for macOS, with virtual workspaces that
work with SIP on.

nook is mostly for me. It replaces [bobrwm](https://github.com/bobrwm/bobrwm),
my previous window manager, and borrows AeroSpace's workspace model. Most of
the code was written by AI, guided by bobrwm and tested on my own setup. Issues
are welcome, but it does what I need and may not grow past that.

## Install

```sh
brew install --cask tale/tap/nook
```

Or with [rootbeer](https://rbpkg.com): `rb.packages({ "nook" })`.

Open Nook, grant it Accessibility when asked, and it starts tiling. It adds
itself to your login items, and its menu bar item can turn tiling off.

## Configure

`~/.config/nook/config.toml` layers over the [built-in config](config.toml),
which lists every key binding and option. Logs go to
`~/Library/Logs/nook.log`.
