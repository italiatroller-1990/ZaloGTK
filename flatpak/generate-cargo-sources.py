#!/usr/bin/env python3
"""Generate checksum-pinned Flatpak Cargo sources using only Python 3.11+."""
import argparse
import json
from pathlib import Path
import tomllib


def generate(lockfile: Path) -> list[dict]:
    packages = tomllib.loads(lockfile.read_text())["package"]
    sources = []
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        source = package.get("source")
        if source is None:  # Application and the vendored zca-rs path dependency.
            continue
        if source != "registry+https://github.com/rust-lang/crates.io-index":
            raise ValueError(f"Unsupported Cargo source: {source}")
        name, version, checksum = package["name"], package["version"], package["checksum"]
        dest = f"cargo/vendor/{name}-{version}"
        sources.extend([
            {"type": "archive", "archive-type": "tar-gzip",
             "url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
             "sha256": checksum, "dest": dest},
            {"type": "inline", "contents": json.dumps({"package": checksum, "files": {}}),
             "dest": dest, "dest-filename": ".cargo-checksum.json"},
        ])
    sources.append({
        "type": "inline", "dest": "cargo", "dest-filename": "config.toml",
        "contents": '[source.crates-io]\nreplace-with = "vendored-sources"\n'
                    '[source.vendored-sources]\ndirectory = "/run/build/zalogtk/cargo/vendor"\n',
    })
    return sources


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="Fail if generated sources differ from Cargo.lock")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    output = root / "flatpak/generated-sources.json"
    contents = json.dumps(generate(root / "Cargo.lock"), indent=2) + "\n"
    if args.check:
        if not output.exists() or output.read_text() != contents:
            raise SystemExit("Flatpak sources are stale; run flatpak/generate-cargo-sources.sh")
        print("Flatpak sources match Cargo.lock")
    else:
        output.write_text(contents)
        print(f"Wrote {output.relative_to(root)}")


if __name__ == "__main__":
    main()
