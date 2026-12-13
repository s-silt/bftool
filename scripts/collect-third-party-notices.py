"""Validate (or regenerate) reviewed, pinned pure-Rust third-party notices.

By default this script validates that the single root Cargo.lock and
THIRD_PARTY_NOTICES.txt match the SHA-256 digests recorded in
licenses/third-party-components.json. It intentionally fails after dependency
changes until notices are recollected from the exact pinned crate sources.
"""

import argparse
import hashlib
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
INVENTORY_PATH = ROOT / "licenses/third-party-components.json"
NOTICES_PATH = ROOT / "THIRD_PARTY_NOTICES.txt"

NOTICE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE", "COPYRIGHT")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_upper(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest().upper()


def is_notice_file(path: Path) -> bool:
    if not path.is_file():
        return False
    upper = path.name.upper()
    if any(upper.startswith(prefix) for prefix in NOTICE_PREFIXES):
        if upper.endswith((".RS", ".C", ".H", ".TOML", ".JSON", ".SH", ".PY", ".EXE")):
            return False
        return True
    return False


def collect_crate_notice_files(crate_dir: Path) -> list[Path]:
    found: list[Path] = []
    # Top-level notice files
    for child in sorted(crate_dir.iterdir(), key=lambda p: p.name.lower()):
        if is_notice_file(child):
            found.append(child)
    # Also collect vendored C library notices (e.g. zstd-sys/zstd/LICENSE & COPYING)
    for sub_name in ("zstd", "src", "vendor"):
        sub = crate_dir / sub_name
        if sub.is_dir():
            for child in sorted(sub.iterdir(), key=lambda p: p.name.lower()):
                if is_notice_file(child):
                    found.append(child)
    return found


def regenerate() -> dict:
    meta_raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=ROOT,
    )
    meta = json.loads(meta_raw.decode("utf-8"))
    workspace_ids = set(meta.get("workspace_members", []))

    components: list[dict] = []
    notice_texts: dict[str, bytes] = {}
    component_entries: list[tuple[dict, list[str], str]] = []

    external_pkgs = [
        pkg
        for pkg in meta["packages"]
        if pkg["id"] not in workspace_ids or pkg["name"] == "zbus_xml"
    ]
    external_pkgs.sort(key=lambda p: (p["name"].lower(), p["version"]))

    for pkg in external_pkgs:
        name = pkg["name"]
        version = pkg["version"]
        license_expr = pkg.get("license") or "SEE NOTICE"
        repo = pkg.get("repository") or ""
        manifest_path = Path(pkg["manifest_path"])
        crate_dir = manifest_path.parent
        source_url = (
            f"https://crates.io/api/v1/crates/{name}/{version}/download"
            if pkg.get("source")
            else f"workspace-vendored:{crate_dir.relative_to(ROOT).as_posix()}"
        )

        files = collect_crate_notice_files(crate_dir) if crate_dir.is_dir() else []
        rel_names: list[str] = []
        hashes: list[str] = []
        for nf in files:
            raw = nf.read_bytes().replace(b"\r\n", b"\n")
            digest = sha256_upper(raw)
            notice_texts.setdefault(digest, raw)
            rel_names.append(nf.relative_to(crate_dir).as_posix())
            if digest not in hashes:
                hashes.append(digest)

        comp = {
            "ecosystem": "rust",
            "name": name,
            "version": version,
            "license": license_expr,
            "repository": repo,
            "notice_files": rel_names,
        }
        components.append(comp)
        component_entries.append((comp, hashes, source_url))

    lines: list[str] = [
        "===== THIRD-PARTY NOTICES =====",
        "",
        (
            "The MIT terms in LICENSE apply to bftool project code. Third-party pure-Rust "
            "and statically linked components retain their respective terms reproduced below. "
            "This pinned single-lock inventory conservatively covers all dependencies resolved "
            "in root Cargo.lock (including build-time dependencies). No external runtime DLLs "
            "(such as zstd.dll, vcruntime140.dll, or WebView2Loader.dll) are redistributed."
        ),
        "",
    ]

    for comp, hashes, source_url in component_entries:
        lines.append(f"Rust: {comp['name']} {comp['version']}")
        lines.append(f"Declared SPDX: {comp['license']}")
        lines.append(f"Source: {source_url}")
        if comp["repository"]:
            lines.append(f"Repository: {comp['repository']}")
        if hashes:
            lines.append(f"Original notice references: {', '.join(hashes)}")
        else:
            lines.append("Original notice references: (declared in crate manifest metadata only)")
        lines.append("")

    lines.append("===== ORIGINAL LICENSE AND NOTICE TEXTS =====")
    lines.append("")

    for digest in sorted(notice_texts.keys()):
        text = notice_texts[digest].decode("utf-8", errors="replace").strip()
        lines.append(f"NOTICE SHA256 {digest}")
        lines.append(text)
        lines.append("")
        lines.append("")

    notices_bytes = ("\n".join(lines).rstrip("\n") + "\n").encode("utf-8")
    NOTICES_PATH.write_bytes(notices_bytes)

    lock_bytes = (ROOT / "Cargo.lock").read_bytes()
    inventory = {
        "schema": 2,
        "scope": (
            "Conservative single-lock pure-Rust Windows x64 Release dependency inventory "
            "(root Cargo.lock only, including statically linked build/runtime crates). "
            "Not a legal certification."
        ),
        "lock_sha256": {
            "Cargo.lock": sha256_bytes(lock_bytes),
        },
        "notices_sha256": sha256_bytes(notices_bytes),
        "components": components,
        "regeneration": (
            "When Cargo.lock changes, review pinned crate original licenses, regenerate "
            "THIRD_PARTY_NOTICES.txt and this inventory via "
            "`python scripts/collect-third-party-notices.py --regenerate`, and run `cargo audit`."
        ),
    }
    INVENTORY_PATH.parent.mkdir(parents=True, exist_ok=True)
    INVENTORY_PATH.write_bytes(
        (json.dumps(inventory, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    )
    return inventory


def validate() -> dict:
    inventory = json.loads(INVENTORY_PATH.read_text(encoding="utf-8"))
    checks = dict(inventory["lock_sha256"])
    checks["THIRD_PARTY_NOTICES.txt"] = inventory["notices_sha256"]
    for name, expected in checks.items():
        actual = sha256_bytes((ROOT / name).read_bytes())
        if actual != expected:
            raise SystemExit(
                f"Reviewed notices are stale or modified: {name}. "
                "Review pinned licenses before packaging."
            )
    return inventory


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--regenerate",
        action="store_true",
        help="Recollect notices from local Cargo cache for the current root Cargo.lock",
    )
    args = parser.parse_args()
    data = regenerate() if args.regenerate else validate()
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(
            (ROOT / "LICENSE").read_bytes() + b"\n\n" + NOTICES_PATH.read_bytes()
        )
    print(f"Validated reviewed notices for {len(data['components'])} pinned pure-Rust components.")
