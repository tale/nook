# Changelog

## [0.2.0](https://github.com/tale/nook/compare/v0.1.0...v0.2.0) (2026-12-18)


### ⚠ BREAKING CHANGES

* group app rules into float, sticky, and workspace lists
* reload the config when it changes, replacing the reload command

### Features

* group app rules into float, sticky, and workspace lists ([9b4a5a4](https://github.com/tale/nook/commit/9b4a5a4e32bc0ce243ecd81f84d71c4b081b8324))
* reload the config when it changes, replacing the reload command ([c262233](https://github.com/tale/nook/commit/c262233d25c3510e7c5c3851a14dc5b014939fe0))
* warn in the menu about config errors and incompatible macOS settings ([31e97c5](https://github.com/tale/nook/commit/31e97c55d3b6fe9740969a1ae679e0ab3762818c))


### Bug Fixes

* follow Cmd-Tab right after a workspace switch ([765ecc7](https://github.com/tale/nook/commit/765ecc7770841fb6a73ed36b7913c644374b7966))
* keep workspaces and floating when tiling turns back on ([650b265](https://github.com/tale/nook/commit/650b26568b150c177723af49ebd164726b44ea84))
* make menu warnings short and open where to fix them ([a589b37](https://github.com/tale/nook/commit/a589b379e09699f136049801d01557bb973e3db5))
* put parked windows back when nook crashes ([3494036](https://github.com/tale/nook/commit/349403657362cd6f42010da049c051e7af9bc2e0))
* put parked windows back when nook crashes outside a panic ([d381c71](https://github.com/tale/nook/commit/d381c7193f384ae8325b2a3a3906c0a0bb9c553a))
* run only resize again while its hotkey is held ([566901e](https://github.com/tale/nook/commit/566901e9fb1aae5a620bfe9990de185cdbfb1b7d))
* stop releasing a null AX value, which crashed nook ([a67cde9](https://github.com/tale/nook/commit/a67cde98e52a605d26947262cda6e4b669e3f2a7))

## 0.1.0 (2026-12-18)

First release.

### Features

* BSP tiling with virtual workspaces, so switching is instant and works with SIP on
* Multiple displays: each shows one workspace, and each workspace has a home display it returns to when replugged
* Follows native focus changes from Cmd-Tab, Mission Control, and full-screen swipes
* Floating and sticky windows by app rule, and dragging to swap or resize tiles
* A menu bar item that shows each display's workspace and can turn tiling off, start nook at login, or quit
* Ships as a signed and notarized Nook.app, installable with Homebrew or rootbeer
