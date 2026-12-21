# Flatpak packaging

`io.github.gavindi.Lookout.json` is the Flatpak manifest, built by the `flatpak` job of `.github/workflows/build.yaml` (pushed to the `build` branch). This document records what's confirmed and what's still needed to build the bundle locally.

## What's confirmed

The `finish-args` GOA permission (`--talk-name=org.gnome.OnlineAccounts`) is verified against [Geary's own Flatpak manifest](https://github.com/flathub/org.gnome.Geary) (a real, shipping GOA-based mail client), not guessed. Geary also talks to `--talk-name=org.gnome.ControlCenter` to deep-link into account settings, which this manifest includes too.

The manifest installs the desktop file, AppStream metainfo, icon, and GSettings schema (compiled with `glib-compile-schemas`), and the GOA settings deep-link works sandboxed: `online_accounts.rs` activates `org.gnome.Settings`' `launch-panel` action (GNOME 48+) or `org.gnome.ControlCenter`'s `ActivatePanel` (≤47) over D-Bus, only falling back to spawning `gnome-control-center` when neither answers - the Flatpak build is granted `--talk-name` for both.

## Evolution Data Server

`--talk-name=org.gnome.evolution.dataserver.*` lets Lookout read the desktop's EDS address books (E1) and maintain its optional read-only calendar mirror (E2). The wildcard is required because EDS uses several names under that prefix - the `Sources5`, `Calendar8` and `AddressBook10` factories, plus backend subprocess names that vary by build and process. Flatpak `--talk-name` matches one bus name per entry, so an exact name would miss the others. It also covers `org.gnome.evolution.dataserver.UserPrompter0`, which Lookout doesn't use.

The E0.1 spike confirmed on the host and inside a Flatpak with this permission that listing sources, opening and querying books, opening calendars, `CreateSources`/`Write`/`Remove`, and the custom-file mirror all work. No `--filesystem` permission for `~/.config/evolution/sources` is needed: E3 will read each source's `Data` property over D-Bus.

No `--talk-name=org.freedesktop.secrets` permission is granted yet. E3.3 will therefore have to fall back to asking for the password in the Flatpak build; adding the keyring permission is a separate decision for when E3.3 is implemented.

## Poppler (attachment preview)

PDF attachment preview (OUTLOOK_PARITY item 7.3) loads `libpoppler-glib.so.8` at runtime, and the GNOME runtime doesn't ship Poppler (checked against 48, 50 and 51). So the manifest builds it as the `poppler` module, preceded by `poppler-data` (CJK and other encodings), both pinned by SHA-256 to the release tarballs on poppler.freedesktop.org. Only the GLib wrapper is built. Qt, the C++ wrapper, the command-line utils, introspection, the test programs and the NSS/gpgme signature backends are off, and Boost, curl and TIFF aren't needed. Everything else Poppler uses (cairo, freetype, fontconfig, lcms2, openjpeg, libjpeg, libpng, brotli, harfbuzz) comes from the runtime. Without the module, Lookout still runs, just without PDF preview.

Office document preview is never offered in the Flatpak: it would have to start the host's LibreOffice, which needs `flatpak-spawn --host`, a sandbox escape.

## What's generated

1. **`cargo-sources.json`** - Flatpak builds offline, so every crate dependency needs to be pre-vendored and checksummed. CI generates it from the tracked `source/Cargo.lock` with Flathub's [`flatpak-cargo-generator.py`](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo) (`build.yaml`'s flatpak job), the same way it's done locally:
   ```
   python3 flatpak-cargo-generator.py /path/to/source/Cargo.lock -o source/flatpak/cargo-sources.json
   ```

## To build the bundle locally

`flatpak-builder` is not part of this repo's dev environment, and building also needs the `org.gnome.Sdk//51` + `org.freedesktop.Sdk.Extension.rust-stable//26.08` runtimes installed (`flatpak install org.gnome.Sdk//51 org.freedesktop.Sdk.Extension.rust-stable//26.08`). Once those exist:

```
flatpak-builder --user --install build-dir source/flatpak/io.github.gavindi.Lookout.json
flatpak run io.github.gavindi.Lookout
```

Then confirm GOA accounts are actually visible from inside the sandbox (the real point of this packaging): if `--talk-name=org.gnome.OnlineAccounts` isn't sufficient in practice, account discovery will fail silently or with a D-Bus `AccessDenied`/`ServiceUnknown` error at the `GoaClient::connect()`/`list_mail_accounts()` call in `lookout-goa`.
