#!/usr/bin/env python3
"""Generate a Homebrew Ruby formula (`wtime.rb`) from release SHA256SUMS.txt."""
import argparse
import pathlib
import re
import sys

DEFAULT_REPO = "mewhhaha/wtime"
PRIMARY_BINARY = "wtime-cli"
EXTRA_BINARIES = ("wtime-aot", "wtime-run", "wtime-bindgen")
ALL_BINARIES = (PRIMARY_BINARY, *EXTRA_BINARIES)
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")


def normalize_version(raw: str) -> tuple[str, str]:
    """Return `(version, tag)` such as `('0.7.0', 'v0.7.0')` after strict validation."""
    cleaned = raw.strip()
    version = cleaned[1:] if cleaned.startswith("v") else cleaned
    if not SEMVER_RE.match(version):
        raise ValueError(f"invalid release version: {raw!r}")
    return version, f"v{version}"


def parse_checksums(text: str) -> dict[str, str]:
    """Parse `SHA256SUMS.txt` lines (`<sha256>  <filename>`) into `{filename: sha256}`."""
    digests: dict[str, str] = {}
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) != 2:
            raise ValueError(f"checksums line {lineno}: expected '<sha256> <filename>', got {raw_line!r}")
        digest, filename = parts[0].lower(), parts[1].lstrip("*")
        if not SHA256_RE.match(digest):
            raise ValueError(f"checksums line {lineno}: invalid SHA-256 digest {parts[0]!r}")
        if filename in digests and digests[filename] != digest:
            raise ValueError(f"checksums line {lineno}: conflicting duplicate digest for {filename!r}")
        digests[filename] = digest
    return digests


def _artifact_url(repo: str, tag: str, binary: str, target: str) -> str:
    return f"https://github.com/{repo}/releases/download/{tag}/{binary}-{tag}-{target}.tar.gz"


def _emit_target_block(
    repo: str,
    tag: str,
    target: str,
    digests: dict[str, str],
    indent: str,
) -> list[str]:
    lines: list[str] = []
    primary_file = f"{PRIMARY_BINARY}-{tag}-{target}.tar.gz"
    lines.append(f'{indent}url "{_artifact_url(repo, tag, PRIMARY_BINARY, target)}"')
    lines.append(f'{indent}sha256 "{digests[primary_file]}"')
    for extra in EXTRA_BINARIES:
        extra_file = f"{extra}-{tag}-{target}.tar.gz"
        lines.append("")
        lines.append(f'{indent}resource "{extra}" do')
        lines.append(f'{indent}  url "{_artifact_url(repo, tag, extra, target)}"')
        lines.append(f'{indent}  sha256 "{digests[extra_file]}"')
        lines.append(f"{indent}end")
    return lines


def generate_formula(version_raw: str, checksums_text: str, repo: str = DEFAULT_REPO) -> str:
    """Validate inputs and render a complete Homebrew Ruby formula for `wtime`."""
    if not REPO_RE.match(repo):
        raise ValueError(f"invalid GitHub repo slug: {repo!r}")
    version, tag = normalize_version(version_raw)
    digests = parse_checksums(checksums_text)

    missing: list[str] = []
    for target in TARGETS:
        for binary in ALL_BINARIES:
            filename = f"{binary}-{tag}-{target}.tar.gz"
            if filename not in digests:
                missing.append(filename)
    if missing:
        raise ValueError("missing required checksum entries: " + ", ".join(missing))

    lines = [
        "# typed: false",
        "# frozen_string_literal: true",
        "",
        "class Wtime < Formula",
        '  desc "WebAssembly interpreter, native AOT compiler, Component Model runtime, and WIT bindgen"',
        f'  homepage "https://github.com/{repo}"',
        f'  version "{version}"',
        '  license any_of: ["MIT", "Apache-2.0"]',
        "",
        '  depends_on "openssl@3"',
        "",
        "  on_macos do",
        "    on_arm do",
        *_emit_target_block(repo, tag, "aarch64-apple-darwin", digests, "      "),
        "    end",
        "    on_intel do",
        *_emit_target_block(repo, tag, "x86_64-apple-darwin", digests, "      "),
        "    end",
        "  end",
        "",
        "  on_linux do",
        "    on_arm do",
        *_emit_target_block(repo, tag, "aarch64-unknown-linux-gnu", digests, "      "),
        "    end",
        "",
        "    on_intel do",
        *_emit_target_block(repo, tag, "x86_64-unknown-linux-gnu", digests, "      "),
        "    end",
        "  end",
        "",
        "  def install",
        f'    bin.install "{PRIMARY_BINARY}"',
    ]
    for extra in EXTRA_BINARIES:
        lines.extend(
            [
                f'    resource("{extra}").stage do',
                f'      bin.install "{extra}"',
                *(['      doc.install "LICENSE.roots"'] if extra == "wtime-run" else []),
                *(['      lib.install "libwtime_tier.so" if File.exist?("libwtime_tier.so")'] if extra == "wtime-aot" else []),
                "    end",
            ]
        )
    lines.extend(
        [
            "  end",
            "",
            "  test do",
            '    assert_match "wtime-cli", shell_output("#{bin}/wtime-cli --help")',
            '    assert_match "wtime-aot", shell_output("#{bin}/wtime-aot --help")',
            '    assert_match version.to_s, shell_output("#{bin}/wtime-run --version")',
            '    assert_match version.to_s, shell_output("#{bin}/wtime-bindgen --version")',
            "  end",
            "end",
            "",
        ]
    )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate Homebrew formula wtime.rb from release SHA256SUMS.txt."
    )
    parser.add_argument("--version", required=True, help="Release version (e.g. 0.7.0 or v0.7.0)")
    parser.add_argument(
        "--checksums",
        required=True,
        type=pathlib.Path,
        help="Path to release SHA256SUMS.txt file",
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        default=None,
        help="Optional output path for wtime.rb (defaults to stdout)",
    )
    parser.add_argument(
        "--repo",
        default=DEFAULT_REPO,
        help=f"GitHub owner/repo slug (default: {DEFAULT_REPO})",
    )
    args = parser.parse_args(argv)

    try:
        checksums_text = args.checksums.read_text(encoding="utf-8")
        formula = generate_formula(args.version, checksums_text, repo=args.repo)
    except (OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(formula, encoding="utf-8")
    else:
        sys.stdout.write(formula)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
