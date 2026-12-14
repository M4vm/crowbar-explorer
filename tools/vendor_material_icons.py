"""Copies Material Icon Theme's icons and name table into assets/material-icons.

Usage (from the repository root, with the npm package unpacked somewhere):
    python -I tools/vendor_material_icons.py <path to unpacked package>

The package: https://www.npmjs.com/package/material-icon-theme (MIT), as
`npm pack material-icon-theme` or the registry's .tgz, unpacked with tar.
Only the icons the table uses are copied, and only names that can match a
single file or folder name (no "a/b" paths). Nothing of the package is run.
"""

import json
import pathlib
import shutil
import sys

# Icons used as a corner mark on a plain folder for projects that have no
# folder icon of their own (see crates/app/src/material.rs).
EXTRA = ["csharp", "cpp", "visualstudio", "roblox", "folder"]


def main() -> None:
    package = pathlib.Path(sys.argv[1])
    manifest = json.loads((package / "dist" / "material-icons.json").read_text("utf-8"))
    version = json.loads((package / "package.json").read_text("utf-8"))["version"]
    out = pathlib.Path("assets") / "material-icons"
    icons_out = out / "icons"
    if icons_out.exists():
        shutil.rmtree(icons_out)
    icons_out.mkdir(parents=True)

    rows = []
    used = set(EXTRA) | {manifest["file"], manifest["folder"]}

    def add(kind: str, table: dict) -> None:
        for key, icon in sorted(table.items()):
            if "/" in key or "\t" in key or not key:
                continue
            rows.append(f"{kind}\t{key.lower()}\t{icon}")
            used.add(icon)

    add("e", manifest["fileExtensions"])
    add("n", manifest["fileNames"])
    add("d", manifest["folderNames"])
    add("E", manifest["light"].get("fileExtensions", {}))
    add("N", manifest["light"].get("fileNames", {}))

    defs = manifest["iconDefinitions"]
    for icon in sorted(used):
        source = package / "dist" / defs[icon]["iconPath"]
        shutil.copyfile(source.resolve(), icons_out / f"{icon}.svg")

    header = [
        f"# Material Icon Theme {version}: kind, lower-case name, icon.",
        "# e extension, n file name, d folder name; E and N in light mode.",
    ]
    (out / "map.tsv").write_text("\n".join(header + rows) + "\n", "utf-8", newline="\n")
    shutil.copyfile(package / "LICENSE", out / "LICENSE")
    (out / "README.md").write_text(
        f"""# Material icons

From [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme)
{version} (npm package `material-icon-theme`), MIT licence: see LICENSE. The theme
draws on Material Design Icons and Material Symbols.

`icons/` holds the {len(used)} icons the name table uses; `map.tsv` maps
extensions, file names and folder names to them. Made by
`tools/vendor_material_icons.py`; run it again to update.
""",
        "utf-8",
        newline="\n",
    )
    print(f"{len(used)} icons, {len(rows)} names, version {version}")


if __name__ == "__main__":
    main()
