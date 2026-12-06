# Third-Party Notices

Aether Tablet is licensed under the Apache License, Version 2.0 (see [LICENSE](LICENSE)).

This file records the third-party components whose licences require attribution or notice
retention when Aether Tablet is distributed. It covers three kinds of material:

1. **Bundled assets** — files copied into the product's output (fonts, icons).
2. **Runtime dependencies** — Rust crates and npm packages that ship inside the binaries or the
   bundled front end.
3. **Build-time dependencies** — tools used to produce the release but not redistributed.

Aether Tablet does **not** vendor third-party source code into this repository. Dependencies are
resolved from crates.io and the npm registry, pinned by `crates/Cargo.lock`,
`src-tauri/Cargo.lock` and `package-lock.json`.

---

## 1. Bundled assets requiring attribution

### Inter (variable font)

- **Package:** `@fontsource-variable/inter` (bundled at build time by Vite)
- **Upstream:** Inter, by Rasmus Andersson — <https://rsms.me/inter/>
- **Licence:** SIL Open Font License, Version 1.1
- **Used by:** `src/main.tsx` (`import '@fontsource-variable/inter/index.css'`)
- **Notice:** The font files are redistributed unmodified inside `dist/assets/`. The OFL requires
  that the copyright notice and the licence accompany the font. The full OFL-1.1 text is included
  in the package's own distribution and is reproduced by reference at
  <https://openfontlicense.org/>.
- **Reserved Font Name:** Inter's OFL declares no Reserved Font Name, so no renaming obligation
  applies to the redistributed files.

### caniuse-lite (browser support data)

- **Package:** `caniuse-lite` (transitive dependency of the build toolchain)
- **Upstream:** <https://caniuse.com>
- **Licence:** CC-BY-4.0
- **Used by:** build-time only (PostCSS / Browserslist). It is **not** copied into the shipped
  application, but its data informs the CSS we emit.
- **Attribution:** Data from caniuse.com, licensed CC-BY-4.0.

### Icons

- **`src-tauri/icons/icon.ico`**, **`src-tauri/icons/icon.png`** — original Aether Tablet artwork,
  © 2026 Lei Meng, licensed under Apache-2.0 as part of this project.
- **`public/aether-mark.svg`** — original Aether Tablet artwork, same terms.
- **`lucide-react`** (UI icon set, ISC licence) — icons are rendered from the package at build
  time. See section 2 for the licence entry.

---

## 2. Runtime dependencies

The complete, pinned dependency graphs are in:

- `crates/Cargo.lock` — Rust workspace crates
- `src-tauri/Cargo.lock` — Tauri desktop shell
- `package-lock.json` — front end

Every entry below is permissive. **No GPL, LGPL or AGPL component is linked into Aether Tablet.**

### 2.1 Rust crates

The workspace resolves 116 third-party crates. Licence families present:

| Licence | Crates |
| --- | ---: |
| MIT OR Apache-2.0 | 68 |
| Unicode-3.0 | 18 |
| MIT | 9 |
| Apache-2.0 OR MIT | 6 |
| MIT/Apache-2.0 | 4 |
| ISC | 2 |
| CDLA-Permissive-2.0 | 2 |
| Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | 1 |
| Unlicense OR MIT | 1 |
| BSD-3-Clause | 1 |
| Apache-2.0 AND ISC | 1 |
| Apache-2.0 OR ISC OR MIT | 1 |
| Zlib | 1 |
| (MIT OR Apache-2.0) AND Unicode-3.0 | 1 |

`Unicode-3.0` appears for the Unicode data tables (identifier tables, normalisation, segmentation).
It is a permissive licence that requires the Unicode copyright notice be retained; the relevant
crates carry it in their own distributions.

To regenerate the exact list:

```powershell
cargo metadata --manifest-path crates/Cargo.toml --format-version 1 |
  ConvertFrom-Json |
  Select-Object -ExpandProperty packages |
  Where-Object { $_.source } |
  Select-Object name, version, license |
  Sort-Object name
```

### 2.2 npm packages

The lockfile resolves 344 packages. Licence families present:

| Licence | Packages |
| --- | ---: |
| MIT | 268 |
| Apache-2.0 | 21 |
| ISC | 15 |
| BSD-2-Clause | 8 |
| BSD-3-Clause | 3 |
| Apache-2.0 OR MIT | 3 |
| CC-BY-4.0 | 1 |
| OFL-1.1 | 1 |
| BlueOak-1.0.0 | 1 |
| MIT-0 | 1 |
| 0BSD | 1 |
| Python-2.0 | 1 |

To regenerate the exact list:

```powershell
node -e "const fs=require('fs');const l=JSON.parse(fs.readFileSync('package-lock.json','utf8'));const out=[];for(const [k,v] of Object.entries(l.packages||{})){if(!k||!v.version)continue;out.push(k.replace('node_modules/','')+'  '+(v.license||'UNKNOWN'));}console.log(out.sort().join('\n'));"
```

---

## 3. Build-time toolchain

These are required to build Aether Tablet from source. They are not redistributed inside the
application, so no notice obligation attaches to the shipped product, but they are listed so a
builder knows what they are installing.

| Tool | Licence |
| --- | --- |
| Rust toolchain (`rust-toolchain.toml` pins 1.100.0) | MIT OR Apache-2.0 |
| Node.js / npm | MIT |
| Tauri CLI (`@tauri-apps/cli`) | Apache-2.0 OR MIT |
| NSIS (downloaded by Tauri's bundler) | zlib/libpng |
| WebView2 (Microsoft Edge runtime) | Microsoft software licence; installed by Windows |

---

## 4. Items not covered / to revisit

| Item | Status | Note |
| --- | --- | --- |
| `docs/screenshots/*.png` | **Not verified** | Product screenshots. If any UI chrome from another product appears in them, they must be replaced before publication. |
| `docs/assets/oss-launch/*` | **Not verified** | Launch artwork and GIF recordings. Same caveat. |
| Model providers | Out of scope | Aether Tablet calls an external provider of the user's choosing. The provider's terms govern that traffic; this repository ships no model weights. |

---

## 5. Reporting an omission

If a third-party component is missing from this file, or a licence obligation is not met, please
open an issue on the repository describing the component and its location in the tree.
