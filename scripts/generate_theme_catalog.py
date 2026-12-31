#!/usr/bin/env python3
"""Generate the built-in + Selene theme catalog.

Source of truth for Selene palettes is app/assets/themes/selene-palettes.json
(copied from https://github.com/mattxslv/Selene, MIT). This script derives a
complete set of RustyStremio theme tokens for every palette and updates:

  * app/src/theme_presets.rs
  * the generated preset blocks in app/ui/pages/theme.slint

Run from the repository root:
    python scripts/generate_theme_catalog.py
"""

from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PALETTES = ROOT / "app" / "assets" / "themes" / "selene-palettes.json"
RUST_OUT = ROOT / "app" / "src" / "theme_presets.rs"
SLINT_THEME = ROOT / "app" / "ui" / "pages" / "theme.slint"

# Existing RustyStremio presets. Kept first so active-preset-idx values from
# older releases continue to point at the same theme.
BUILTIN = [
    ("stremio-official", "Stremio Official (Purple)", "#7b5bf5", "#0c0b11", "#1a173e", "#151320", "#201e2f", "#ffffffe6"),
    ("dracula-dark", "Dracula Dark", "#bd93f9", "#282a36", "#44475a", "#21222c", "#6272a4", "#f8f8f2"),
    ("nordic-frost", "Nordic Frost (Nord)", "#88c0d0", "#2e3440", "#3b4252", "#434c5e", "#4c566a", "#eceff4"),
    ("catppuccin-mocha", "Catppuccin Mocha", "#cba6f7", "#1e1e2e", "#181825", "#313244", "#45475a", "#cdd6f4"),
    ("tokyo-night-classic", "Tokyo Night", "#7aa2f7", "#1a1b26", "#24283b", "#1f2335", "#414868", "#c0caf5"),
    ("cyberpunk-neon", "Cyberpunk Neon", "#ff007f", "#0d0221", "#02010a", "#190a38", "#2b0b57", "#00f5d4"),
    ("rose-pine-moon", "Rose Pine Moon", "#ea9a97", "#232136", "#2a273f", "#393552", "#44415a", "#e0def4"),
    ("gruvbox-dark", "Gruvbox Dark", "#fe8019", "#1d2021", "#282828", "#3c3836", "#504945", "#ebdbb2"),
    ("midnight-blue", "Midnight Blue Studio", "#3b82f6", "#0b132b", "#1c2541", "#111b36", "#1e294b", "#ffffff"),
    ("emerald-cyber", "Emerald Cyber", "#10b981", "#064e3b", "#047857", "#065f46", "#059669", "#ffffff"),
    ("sunset-crimson", "Sunset Crimson", "#f43f5e", "#4c0519", "#881337", "#9f1239", "#be123c", "#ffffff"),
    ("snow-light", "Snow Light Mode", "#6366f1", "#f8fafc", "#e2e8f0", "#ffffff", "#cbd5e1", "#0f172a"),
    ("cream-coral", "Cream & Coral Warm", "#f97316", "#fafaf9", "#f5f5f4", "#ffffff", "#e7e5e4", "#1c1917"),
    ("oled-black", "OLED Pitch Black", "#a855f7", "#000000", "#121212", "#181818", "#282828", "#ffffff"),
]

# Default wallpaper (from Selene's Walls collection) for each built-in palette.
BUILTIN_WALLPAPERS = {
    "stremio-official": "matte-black__0-ship-at-sea",
    "dracula-dark": "miasma__01-nature-of-fear",
    "nordic-frost": "nord__0-black-moon",
    "catppuccin-mocha": "catppuccin__1-totoro",
    "tokyo-night-classic": "tokyo-night__0-winding-road",
    "cyberpunk-neon": "hackerman__1-synth-scape",
    "rose-pine-moon": "rose-pine__1-funky-shapes",
    "gruvbox-dark": "gruvbox__1-the-backwater",
    "midnight-blue": "retro-82__1-in-the-groove",
    "emerald-cyber": "osaka-jade__1-glowing-city",
    "sunset-crimson": "miasma__01-nature-of-fear",
    "snow-light": "white__1-white",
    "cream-coral": "catppuccin-latte__1-color-fade",
    "oled-black": "vantablack__0-dot-hands",
}

# Curated semantic status colours for Selene palettes. Where a palette has no
# red/amber/green signals (monochrome themes) muted, legible variants are used.
SELENE_SEMANTICS = {
    "selene": ("#3ddc84", "#f6c700", "#ff6b6b", "#9ccbff"),
    "catppuccin-latte": ("#40a02b", "#df8e1d", "#d20f39", "#179299"),
    "catppuccin": ("#a6e3a1", "#f9e2af", "#f38ba8", "#94e2d5"),
    "ethereal": ("#92a593", "#e9bb4f", "#ed5b5a", "#a3bfd1"),
    "everforest": ("#a7c080", "#dbbc7f", "#e67e80", "#83c092"),
    "flexoki-light": ("#879a39", "#d0a215", "#d14d41", "#3aa99f"),
    "gruvbox": ("#a9b665", "#d8a657", "#ea6962", "#89b482"),
    "hackerman": ("#4fe88f", "#50f7d4", "#50f872", "#7cf8f7"),
    "kanagawa": ("#76946a", "#c0a36e", "#c34043", "#7e9cd8"),
    "last-horizon": ("#87a9b0", "#c0a36e", "#c38b7b", "#c4d8e2"),
    "lumon": ("#5e95bc", "#e0b974", "#d98b8b", "#8bc9eb"),
    "lupine": ("#2f9e44", "#c9a227", "#c900c4", "#026fde"),
    "matte-black": ("#5fb878", "#ffc107", "#d35f5f", "#e68e0d"),
    "miasma": ("#5f875f", "#c9a554", "#b36d43", "#78824b"),
    "nord": ("#a3be8c", "#ebcb8b", "#bf616a", "#88c0d0"),
    "osaka-jade": ("#549e6a", "#a2734b", "#ff5345", "#2dd5b7"),
    "retro-82": ("#028391", "#e97b3c", "#f85525", "#8cbfb8"),
    "ristretto": ("#adda78", "#f9cc6c", "#fd6883", "#85dacc"),
    "rose-pine": ("#286983", "#ea9d34", "#b4637a", "#56949f"),
    "solitude": ("#8bb59a", "#c9bd8b", "#c98b8b", "#8ba5c9"),
    "tokyo-night": ("#9ece6a", "#e0af68", "#f7768e", "#449dab"),
    "vantablack": ("#b6b6b6", "#cecece", "#a4a4a4", "#b0b0b0"),
    "white": ("#3e3e3e", "#4a4a4a", "#2a2a2a", "#1a1a1a"),
}


def rgb(value: str) -> tuple[int, int, int]:
    value = value.strip().lstrip("#")
    if len(value) == 8:
        value = value[:6]
    return tuple(int(value[i:i + 2], 16) for i in (0, 2, 4))


def as_hex(channels: tuple[float, float, float]) -> str:
    return "#%02x%02x%02x" % tuple(max(0, min(255, round(c))) for c in channels)


def mix(a: str, b: str, amount: float) -> str:
    ca, cb = rgb(a), rgb(b)
    return as_hex(tuple(ca[i] * (1.0 - amount) + cb[i] * amount for i in range(3)))


def distance(a: str, b: str) -> float:
    ca, cb = rgb(a), rgb(b)
    return sum((ca[i] - cb[i]) ** 2 for i in range(3)) ** 0.5


def parse_xaml_colors(palette_id: str) -> dict[str, str]:
    path = ROOT / "app" / "assets" / "themes" / f"{palette_id}.xaml"
    if not path.exists():
        return {}
    text = path.read_text(encoding="utf-8")
    colors = re.findall(r'<Color x:Key="([^"]+)">#([0-9A-Fa-f]{8})</Color>', text)
    parsed = {key: "#" + value[2:].lower() for key, value in colors}
    for key, value in re.findall(r'<sys:String x:Key="([^"]+)">([^<]*)</sys:String>', text):
        parsed[key] = value
    return parsed


def selene_preset(palette: dict, xaml: dict[str, str], index: int) -> dict[str, str]:
    palette_id = palette["Id"]
    mode = palette["Mode"].lower()
    wallpaper_path = xaml.get("SeleneDefaultWallpaper", "").strip()
    if not wallpaper_path:
        wallpaper_path = "Wallpapers/matte-black/0-ship-at-sea.jpg"
    wallpaper = wallpaper_path.removeprefix("Wallpapers/").rsplit(".", 1)[0].replace("/", "__")
    bg = palette["Background"].lower()
    fg = palette["Foreground"].lower()
    accent = palette["Accent"].lower()

    control = xaml.get("ControlBackgroundColor", "").lower()
    if palette_id == "white":
        secondary = "#f5f5f5"
    elif not control or distance(control, bg) < 10:
        secondary = mix(bg, fg, 0.10 if mode == "dark" else 0.06)
    else:
        secondary = control

    if mode == "dark":
        card = mix(bg, secondary, 0.62)
        if distance(card, bg) < 5:
            card = mix(bg, fg, 0.07)
    else:
        card = mix(bg, "#ffffff", 0.55)
    border = mix(card, fg, 0.18 if mode == "dark" else 0.16)
    success, warning, danger, info = SELENE_SEMANTICS.get(
        palette_id, ("#22b365", "#f6c700", "#dc2626", accent)
    )
    return {
        "id": f"selene-{palette_id}",
        "name": f"Selene · {palette['Name']}",
        "family": "Selene",
        "wallpaper": wallpaper,
        "mode": "Light" if mode == "light" else "Dark",
        "accent": accent,
        "background": bg,
        "secondary": secondary,
        "card": card,
        "border": border,
        "text": fg,
        "success": success,
        "warning": warning,
        "danger": danger,
        "info": info,
    }


def build_catalog() -> list[dict[str, str]]:
    catalog = []
    for preset_id, name, accent, bg, secondary, card, border, text in BUILTIN:
        mode = "Light" if sum(rgb(bg)) / 3 > 128 else "Dark"
        catalog.append({
            "id": preset_id,
            "name": name,
            "family": "Stremio",
            "mode": mode,
            "wallpaper": BUILTIN_WALLPAPERS.get(preset_id, "matte-black__0-ship-at-sea"),
            "accent": accent,
            "background": bg,
            "secondary": secondary,
            "card": card,
            "border": border,
            "text": text,
            "success": "#22b365",
            "warning": "#f6c700",
            "danger": "#dc2626",
            "info": "#1245a6",
        })
    palettes = json.loads(PALETTES.read_text(encoding="utf-8"))
    for palette in palettes:
        catalog.append(selene_preset(palette, parse_xaml_colors(palette["Id"]), len(catalog)))
    return catalog


def write_rust(catalog: list[dict[str, str]]) -> None:
    lines = [
        "//! Built-in and Selene theme palette catalog.",
        "//!",
        "//! Generated by `scripts/generate_theme_catalog.py`. Do not edit by hand.",
        "",
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
        "pub struct ThemePreset {",
        "    pub id: &'static str,",
        "    pub name: &'static str,",
        "    pub family: &'static str,",
        "    pub mode: &'static str,",
        "    pub wallpaper: &'static str,",
        "    pub accent: &'static str,",
        "    pub background: &'static str,",
        "    pub secondary: &'static str,",
        "    pub card: &'static str,",
        "    pub border: &'static str,",
        "    pub text: &'static str,",
        "    pub success: &'static str,",
        "    pub warning: &'static str,",
        "    pub danger: &'static str,",
        "    pub info: &'static str,",
        "}",
        "",
        "pub const PRESETS: &[ThemePreset] = &[",
    ]
    keys = ["id", "name", "family", "mode", "wallpaper", "accent", "background", "secondary", "card", "border", "text", "success", "warning", "danger", "info"]
    for entry in catalog:
        fields = ", ".join(f'{key}: "{entry[key]}"' for key in keys)
        lines.append(f"    ThemePreset {{ {fields} }},")
    lines.extend([
        "];",
        "",
        "pub fn find_by_id(id: &str) -> Option<&'static ThemePreset> {",
        "    PRESETS.iter().find(|preset| preset.id == id)",
        "}",
        "",
        "pub fn find_by_name(name: &str) -> Option<&'static ThemePreset> {",
        "    PRESETS.iter().find(|preset| preset.name == name)",
        "}",
        "",
        "pub fn preset_index(id: &str) -> Option<i32> {",
        "    PRESETS",
        "        .iter()",
        "        .position(|preset| preset.id == id)",
        "        .and_then(|index| i32::try_from(index).ok())",
        "}",
        "",
    ])
    RUST_OUT.write_text("\n".join(lines), encoding="utf-8", newline="\n")


def write_slint(catalog: list[dict[str, str]]) -> None:
    text = SLINT_THEME.read_text(encoding="utf-8")

    struct = """struct ThemePreset {
    id: string,
    name: string,
    family: string,
    mode: string,
    wallpaper: string,
    accent: color,
    background: color,
    secondary: color,
    card: color,
    border: color,
    text: color,
    success: color,
    warning: color,
    danger: color,
    info: color,
}"""
    text, count = re.subn(r"struct ThemePreset \{.*?\}", struct, text, count=1, flags=re.S)
    if count != 1:
        raise SystemExit("ThemePreset struct not found")

    entries = []
    for p in catalog:
        entries.append(
            '        {{ id: "{id}", name: "{name}", family: "{family}", mode: "{mode}", wallpaper: "{wallpaper}", '
            "accent: {accent}, background: {background}, secondary: {secondary}, card: {card}, "
            "border: {border}, text: {text}, success: {success}, warning: {warning}, "
            "danger: {danger}, info: {info} }},".format(**p)
        )
    new_presets = "    private property <[ThemePreset]> presets: [\n" + "\n".join(entries) + "\n    ];"
    text, count = re.subn(
        r"    private property <\[ThemePreset\]> presets: \[.*?\n    \];",
        lambda _: new_presets,
        text,
        count=1,
        flags=re.S,
    )
    if count != 1:
        raise SystemExit("presets property not found")

    names = ", ".join(f'"{p["name"]}"' for p in catalog)
    new_names = "    private property <[string]> preset-names: [\n        " + names + "\n    ];"
    # Keep one name per line for readable diffs.
    new_names = "    private property <[string]> preset-names: [\n" + ",\n".join(
        f'        "{p["name"]}"' for p in catalog
    ) + "\n    ];"
    text, count = re.subn(
        r"    private property <\[string\]> preset-names: \[.*?\n    \];",
        lambda _: new_names,
        text,
        count=1,
        flags=re.S,
    )
    if count != 1:
        raise SystemExit("preset-names property not found")

    select_lines = ["    public function select-preset-by-name(name: string) {"]
    for index, p in enumerate(catalog):
        prefix = "if" if index == 0 else "else if"
        values = ", ".join(p[key] for key in ["accent", "background", "secondary", "card", "border", "text", "success", "warning", "danger", "info"])
        select_lines.append(
            f'        {prefix} (name == "{p["name"]}") {{ root.selected-preset-idx = {index}; root.apply-theme({values}, "{p["wallpaper"]}"); }}'
        )
    select_lines.append("    }")
    new_select = "\n".join(select_lines) + "\n"
    text, count = re.subn(
        r"    public function select-preset-by-name\(name: string\) \{.*?\n    \}\n",
        lambda _: new_select,
        text,
        count=1,
        flags=re.S,
    )
    if count != 1:
        raise SystemExit("select-preset-by-name not found")

    # Keep reset aligned with the default preset.
    default = catalog[0]
    values = ", ".join(default[key] for key in ["accent", "background", "secondary", "card", "border", "text", "success", "warning", "danger", "info"])
    text, count = re.subn(
        r"(?m)^(\s*)root\.apply-theme\([^\n]*\);",
        f'root.apply-theme({values}, "{default["wallpaper"]}");',
        text,
        count=1,
    )
    if count != 1:
        raise SystemExit("reset default apply-theme not found")

    SLINT_THEME.write_text(text, encoding="utf-8", newline="\n")


def main() -> None:
    catalog = build_catalog()
    write_rust(catalog)
    write_slint(catalog)
    print(f"generated {len(catalog)} theme presets ({len(BUILTIN)} built-in + {len(catalog) - len(BUILTIN)} Selene)")


if __name__ == "__main__":
    main()
