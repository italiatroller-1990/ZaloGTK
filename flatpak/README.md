# Building ZaloGTK 0.1.1 as a Flatpak

The manifest builds this checkout against GNOME 50, which satisfies the GTK
4.14 and libadwaita 1.8 minimums. Cargo dependencies are pinned by the checksums
in `Cargo.lock`; the Cargo build itself runs offline.

Install `flatpak` and `flatpak-builder` using your distribution's package
manager, then:

```sh
flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak-builder --user --install-deps-from=flathub --disable-rofiles-fuse --repo=flatpak-repo flatpak-build flatpak/io.github.zalogtk.json
flatpak build-bundle flatpak-repo target/ZaloGTK-0.1.1.flatpak io.github.zalogtk
flatpak install --user target/ZaloGTK-0.1.1.flatpak
flatpak run io.github.zalogtk
```

The SDK and crate archives need network access on the first build. The
manifest grants network, display, audio playback, Secret Service, and Downloads
access. File chooser access uses the desktop portal. Account caches normally
live under Flatpak's application data directory; host ZaloGTK data remains
accessible for compatibility.

Regenerate sources whenever `Cargo.lock` changes, using Python 3.11+:

```sh
./flatpak/generate-cargo-sources.sh
python3 flatpak/generate-cargo-sources.py --check
```

The source generator needs no downloaded scripts or Python packages. The CI
Flatpak job builds the manifest and uploads a test bundle. It does not publish
to Flathub.
