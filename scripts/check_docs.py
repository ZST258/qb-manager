"""Dependency-free release documentation, link, workflow, and diagram checks."""

from __future__ import annotations

import re
import sys
import urllib.parse
import xml.etree.ElementTree as ET
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
ERRORS: list[str] = []


def fail(message: str) -> None:
    ERRORS.append(message)


def read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        fail(f"cannot read {path.relative_to(ROOT)}: {error}")
        return ""


def github_anchors(markdown: str) -> set[str]:
    anchors: set[str] = set()
    seen: dict[str, int] = {}
    for match in re.finditer(r"^#{1,6}\s+(.+?)\s*#*\s*$", markdown, re.MULTILINE):
        title = re.sub(r"<[^>]+>", "", match.group(1))
        title = re.sub(r"!?\[([^]]*)\]\([^)]*\)", r"\1", title)
        title = title.replace("`", "").strip().lower()
        slug = "".join(char for char in title if char.isalnum() or char in " -_")
        slug = re.sub(r"[\s_]+", "-", slug).strip("-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        anchors.add(slug if count == 0 else f"{slug}-{count}")
    return anchors


INLINE_LINK = re.compile(r"!?\[[^]]*\]\((<[^>]+>|[^)\s]+)(?:\s+[^)]*)?\)")
REFERENCE_LINK = re.compile(r"^\s*\[[^]]+\]:\s*(<[^>]+>|\S+)", re.MULTILINE)


def markdown_targets(markdown: str) -> list[str]:
    targets = [match.group(1) for match in INLINE_LINK.finditer(markdown)]
    targets.extend(match.group(1) for match in REFERENCE_LINK.finditer(markdown))
    return [target[1:-1] if target.startswith("<") and target.endswith(">") else target for target in targets]


def validate_markdown() -> None:
    bilingual = [
        (Path("README.md"), Path("README.zh-CN.md")),
        (Path("CONTRIBUTING.md"), Path("CONTRIBUTING.zh-CN.md")),
        (Path("docs/architecture.md"), Path("docs/architecture.zh-CN.md")),
        (Path("docs/configuration.md"), Path("docs/configuration.zh-CN.md")),
        (Path("docs/deployment.md"), Path("docs/deployment.zh-CN.md")),
        (Path("docs/recovery.md"), Path("docs/recovery.zh-CN.md")),
        (Path("docs/release-checklist.md"), Path("docs/release-checklist.zh-CN.md")),
        (Path("docs/getting-started.md"), Path("docs/getting-started.zh-CN.md")),
        (Path("docs/interface-guide.md"), Path("docs/interface-guide.zh-CN.md")),
    ]
    for english_rel, chinese_rel in bilingual:
        english = ROOT / english_rel
        chinese = ROOT / chinese_rel
        if not english.is_file() or not chinese.is_file():
            fail(f"missing bilingual pair: {english_rel} / {chinese_rel}")
            continue
        english_text = read(english)
        chinese_text = read(chinese)
        english_levels = re.findall(r"^(#{1,6})\s+", english_text, re.MULTILINE)
        chinese_levels = re.findall(r"^(#{1,6})\s+", chinese_text, re.MULTILINE)
        if not english_levels or not chinese_levels:
            fail(f"missing document title: {english_rel} / {chinese_rel}")
        elif english_levels != chinese_levels:
            fail(f"bilingual heading hierarchy differs: {english_rel} / {chinese_rel}")
        english_resolved = {
            (english.parent / urllib.parse.unquote(target.split("#", 1)[0])).resolve()
            for target in markdown_targets(english_text)
            if target and not target.startswith(("#", "http://", "https://", "mailto:"))
        }
        chinese_resolved = {
            (chinese.parent / urllib.parse.unquote(target.split("#", 1)[0])).resolve()
            for target in markdown_targets(chinese_text)
            if target and not target.startswith(("#", "http://", "https://", "mailto:"))
        }
        if chinese.resolve() not in english_resolved:
            fail(f"English document does not link to Chinese peer: {english_rel}")
        if english.resolve() not in chinese_resolved:
            fail(f"Chinese document does not link to English peer: {chinese_rel}")

    markdown_files = sorted(
        path
        for path in ROOT.rglob("*.md")
        if not any(part in {".git", "target"} for part in path.parts)
    )
    anchor_cache: dict[Path, set[str]] = {}
    for source in markdown_files:
        source_text = read(source)
        for raw_target in markdown_targets(source_text):
            target = urllib.parse.unquote(raw_target)
            if not target or target.startswith(("http://", "https://", "mailto:", "tel:")):
                continue
            path_part, separator, anchor = target.partition("#")
            destination = source if not path_part else (source.parent / path_part).resolve()
            try:
                destination.relative_to(ROOT)
            except ValueError:
                fail(f"local link escapes repository: {source.relative_to(ROOT)} -> {raw_target}")
                continue
            if not destination.exists():
                fail(f"broken local link: {source.relative_to(ROOT)} -> {raw_target}")
                continue
            if separator and anchor and destination.suffix.lower() == ".md":
                anchors = anchor_cache.setdefault(destination, github_anchors(read(destination)))
                if anchor.lower() not in anchors:
                    fail(f"broken Markdown anchor: {source.relative_to(ROOT)} -> {raw_target}")


def validate_workflows() -> None:
    use_pattern = re.compile(r"^(\s*)-\s+uses:\s*([^#\s]+)", re.MULTILINE)
    for workflow in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
        text = read(workflow)
        lines = text.splitlines()
        for match in use_pattern.finditer(text):
            action = match.group(2)
            if action.startswith(("./", "docker://")):
                continue
            if "@" not in action:
                fail(f"Action has no immutable ref: {workflow.relative_to(ROOT)}: {action}")
                continue
            reference = action.rsplit("@", 1)[1]
            if not re.fullmatch(r"[0-9a-f]{40}", reference):
                fail(f"Action is not pinned to a full commit SHA: {workflow.relative_to(ROOT)}: {action}")

        for index, line in enumerate(lines):
            checkout = re.match(r"^(\s*)-\s+uses:\s*actions/checkout@[0-9a-f]{40}", line)
            if not checkout:
                continue
            indentation = len(checkout.group(1))
            block: list[str] = []
            for following in lines[index + 1 :]:
                stripped = following.lstrip()
                if len(following) - len(stripped) == indentation and stripped.startswith("- "):
                    break
                block.append(following)
            if not any(re.match(r"^\s+persist-credentials:\s*false\s*$", item) for item in block):
                fail(f"checkout persists credentials: {workflow.relative_to(ROOT)}:{index + 1}")


def package_version() -> str:
    cargo = read(ROOT / "Cargo.toml")
    package = cargo.split("[package]", 1)[-1].split("\n[", 1)[0]
    match = re.search(r'^version\s*=\s*"([^"]+)"', package, re.MULTILINE)
    if not match:
        fail("Cargo.toml package version is missing")
        return "unknown"
    return match.group(1)


def validate_version() -> None:
    version = package_version()
    lock = read(ROOT / "Cargo.lock")
    lock_match = re.search(
        r'\[\[package\]\]\s+name = "qb-manager"\s+version = "([^"]+)"', lock
    )
    if not lock_match or lock_match.group(1) != version:
        fail(f"Cargo.lock qb-manager version does not match Cargo.toml {version}")
    required = {
        Path("CHANGELOG.md"): f"## [{version}]",
        Path("README.md"): f"`{version}`",
        Path("README.zh-CN.md"): f"`{version}`",
        Path("deploy/compose.yaml"): f"qb-manager:{version}",
    }
    for relative, marker in required.items():
        if marker not in read(ROOT / relative):
            fail(f"version marker {marker!r} missing from {relative}")
    stale = "0.3.0"
    for relative in [
        Path("README.md"),
        Path("README.zh-CN.md"),
        Path("SECURITY.md"),
        Path("CONTRIBUTING.md"),
        Path("CONTRIBUTING.zh-CN.md"),
        Path("config.example.yaml"),
        Path("deploy/compose.yaml"),
        *sorted(Path("docs").glob("*.md")),
    ]:
        if stale in read(ROOT / relative):
            fail(f"stale pre-1.0 version {stale} remains in {relative}")


def parse_xml(path: Path) -> ET.Element | None:
    try:
        return ET.parse(path).getroot()
    except (OSError, ET.ParseError) as error:
        fail(f"invalid XML {path.relative_to(ROOT)}: {error}")
        return None


def validate_diagrams() -> None:
    diagram_dir = ROOT / "docs/diagrams"
    for source in sorted(diagram_dir.glob("*.drawio")):
        root = parse_xml(source)
        if root is None:
            continue
        if root.tag != "mxfile" or not root.findall("diagram"):
            fail(f"Draw.io source is not editable mxGraph XML: {source.relative_to(ROOT)}")
        for diagram in root.findall("diagram"):
            if diagram.find("mxGraphModel/root") is None:
                fail(f"Draw.io page has no mxGraphModel: {source.relative_to(ROOT)}")
        stem = source.with_suffix("")
        for suffix in (".en.svg", ".zh-CN.svg"):
            export = Path(f"{stem}{suffix}")
            if not export.is_file():
                fail(f"missing bilingual SVG export for {source.relative_to(ROOT)}: {export.name}")
    for image in sorted(diagram_dir.glob("*.svg")):
        root = parse_xml(image)
        if root is not None and root.tag.rsplit("}", 1)[-1] != "svg":
            fail(f"SVG export has wrong root element: {image.relative_to(ROOT)}")

    system_path = diagram_dir / "system-architecture.drawio"
    system = parse_xml(system_path)
    if system is not None:
        pages = {page.get("name"): page for page in system.findall("diagram")}
        expected = {
            "English": [
                "Interaction layer",
                "Adapter layer",
                "Business worker layer",
                "Persistence and external-system layer",
            ],
            "简体中文": ["交互层", "适配层", "业务 worker 层", "持久化 / 外部系统层"],
        }
        if set(pages) != set(expected):
            fail("system architecture must contain exactly English and Simplified Chinese pages")
        for language, layer_names in expected.items():
            page = pages.get(language)
            if page is None:
                continue
            model = page.find("mxGraphModel")
            if model is None or model.get("background", "").upper() != "#FFFFFF":
                fail(f"system architecture {language} page must use a white canvas")
                continue
            cells = page.findall(".//mxCell")
            layers = [next((cell for cell in cells if cell.get("id") == f"l{number}"), None) for number in range(1, 5)]
            if any(layer is None for layer in layers) or [layer.get("value") for layer in layers if layer is not None] != layer_names:
                fail(f"system architecture {language} page does not have the required four layers")
            for cell in cells:
                value = cell.get("value", "")
                style = cell.get("style", "")
                if value and "fontFamily=Helvetica" not in style:
                    fail(f"system architecture {language} cell {cell.get('id')} is not Helvetica")
                if value and "fontColor=#333333" not in style:
                    fail(f"system architecture {language} cell {cell.get('id')} has no explicit black text")
                colors = re.findall(r"(?:fillColor|strokeColor|fontColor)=(#[0-9A-Fa-f]{6})", style)
                if any(color.upper() not in {"#FFFFFF", "#F5F5F5", "#333333"} for color in colors):
                    fail(f"system architecture {language} cell {cell.get('id')} is not black and white")
                if "image=" in style or "shape=image" in style:
                    fail(f"system architecture {language} contains a non-built-in image shape")
                if cell.get("edge") == "1" and "endArrow=blockThin" not in style:
                    fail(f"system architecture {language} edge {cell.get('id')} has a non-standard arrow")

    for suffix, title in (("en", "four-layer system architecture"), ("zh-CN", "四层系统架构")):
        export = diagram_dir / f"system-architecture.{suffix}.svg"
        raw = read(export)
        colors = {color.lower() for color in re.findall(r"#[0-9A-Fa-f]{6}", raw)}
        if not colors.issubset({"#333333", "#f5f5f5"}) or "Helvetica" not in raw or title not in raw:
            fail(f"system architecture SVG is not the matching black/white Helvetica export: {export.name}")

    low_io = read(diagram_dir / "low-io-serialization.drawio")
    for marker in (
        "Single archive worker",
        "durable phase boundaries",
        "disk_io_concurrency = 1",
        "SQLite queue (≤ 1024)",
        "单归档 worker",
        "durable phase 边界",
        "SQLite 队列（≤ 1024）",
    ):
        if marker not in low_io:
            fail(f"low-I/O diagram is missing current worker/queue marker: {marker}")


def validate_public_identifiers() -> None:
    paths = [
        ROOT / "README.md",
        ROOT / "README.zh-CN.md",
        ROOT / "SECURITY.md",
        ROOT / "CONTRIBUTING.md",
        ROOT / "CONTRIBUTING.zh-CN.md",
        *sorted((ROOT / "docs").glob("*.md")),
    ]
    forbidden = ("bigdisk", "/root/.config", "/emby/google")
    for path in paths:
        text = read(path)
        for marker in forbidden:
            if marker in text:
                fail(f"public documentation contains private deployment marker {marker!r}: {path.relative_to(ROOT)}")


def main() -> int:
    validate_markdown()
    validate_workflows()
    validate_version()
    validate_diagrams()
    validate_public_identifiers()
    if ERRORS:
        for error in ERRORS:
            print(f"error: {error}", file=sys.stderr)
        return 1
    print("documentation links, bilingual structure, versions, diagrams, and action pins ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
