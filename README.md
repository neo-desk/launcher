# Launcher

A search box that opens apps. ⌘' (Ctrl+' on Windows) brings it up from anywhere, on the screen being used. The search is fuzzy and always shows the closest matches, and apps opened often rank higher. On Linux, bind `neo-launcher` to a key in the window manager; each app shows the icon its desktop entry names, from the icon theme (`icon-theme` under `[desktop]` in `neo.toml`, else GNOME's or KDE's, then `hicolor`), PNG or SVG. Before anything is typed, the apps opened most and most lately come first: each opening adds to an app's weight and the weight halves every week, so yesterday's app stands above one used often a month ago, and the same weight settles a search between two names that fit alike.

Part of [Neo](https://github.com/neo-desk/toolkit), whose toolkit and shared parts it takes at the revision named in `Cargo.toml`.

```sh
cargo run                         # run it from here
cargo xtask install               # build it and add it to this computer's app launcher, following stable
cargo xtask install --from stable # or install the newest release (or --from nightly)
cargo xtask uninstall
cargo test
```

## Releases and updates

A tag `vX.Y.Z` matching the version in `Cargo.toml` releases that version on the **stable** channel; `main` is released every night it changes on the **nightly** channel, as the pre-release tagged `nightly` (`.github/workflows/release.yml`). An installed Launcher looks at its channel when it starts, and installs anything newer to run from the next time it opens; while it runs, a notification says when something new is out. Its settings (⌘, or Ctrl+,) choose the channel, or Settings ▸ Updates does for every Neo app.
