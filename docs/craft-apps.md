# Which Craft app for what

Written by `python3 scripts/tools/amux_tools.py guide` from `tools/registry.json`. Edit the registry, then run it again; `scripts/tools/test_tools.py` fails while the two differ. The Craft tab's Apps view and the workers' `craft_apps` tool show the same words.

Opening a file in one of the listed formats opens its app, once the app is installed (Craft > Apps). On a phone the built-in viewer comes first, with the app in the ⋯ menu.

| You want to | App |
|---|---|
| Slides: pitch decks and talks, including editing a PowerPoint file | [DeckCraft](#deckcraft) |
| Letters, reports, contracts: text with styles, comments and tracked changes, including Word files | [WordCraft](#wordcraft) |
| Spreadsheets with formulas, charts and several sheets, including Excel files; looking through a CSV | [GridCraft](#gridcraft) |
| Existing PDFs: read, comment, fill in, sign, redact, combine, split, recognize scanned text | [PdfCraft](#pdfcraft) |
| Screens for an app or website, clickable prototypes, component sets, reading a Figma or Sketch file | [FigCraft](#figcraft) |
| Logos, icons, illustrations, diagrams, one-page art that must stay sharp at any size | [VectorCraft](#vectorcraft) |
| Posters, flyers, brochures, magazines and letterhead: multi-page layout with master pages and print-ready PDF | [DesignCraft](#designcraft) |
| Pictures made of pixels: retouch, cut out, combine, resize, layers and masks, Photoshop files | [PhotoCraft](#photocraft) |
| Developing camera photos: exposure, color, crop and noise on raw files, many at a time, never changing the original | [LightCraft](#lightcraft) |
| Drawn 2D animation: characters, cartoons, explainers, banner animation, frame by frame or with tweens and bones. Opens Adobe Animate .fla files | [AniCraft](#anicraft) |
| Animated logos, titles, lower thirds, transitions and compositing in layers, with effects and expressions | [EffectCraft](#effectcraft) |
| Editing video: cut, order and caption clips on a multi-track timeline with sound | [FilmCraft](#filmcraft) |
| Recording, cleaning, arranging and mixing voice or sound on tracks: podcasts, voice-over, film sound | [SoundCraft](#soundcraft) |
| Making music: beats, loops, patterns, synths, MIDI, whole songs | [LoopCraft](#loopcraft) |
| 3D: modeling, sculpting, rigging, animation, simulation and rendering | [Blender](#blender) |
| Drawings to scale: floor plans, parts, DXF and DWG files, dimensions | [CADCraft](#cadcraft) |
| Surfaces for 3D built from nodes: metal, wood, fabric, with maps for any engine | [MaterialCraft](#materialcraft) |
| Painting color, wear and detail straight onto a 3D model | [TextureCraft](#texturecraft) |
| Finding out how a program, app, site or file works, with evidence, and rebuilding it | [Craft Anything](#craft-anything) |

## Documents

### DeckCraft

Presentations: slides, opened from and saved as PowerPoint too.

- **Use it for:** Slides: pitch decks and talks, including editing a PowerPoint file.
- **Use something else for:** A document people read alone: wordcraft or designcraft.
- **Opens from Files:** `.deckcraft`, `.pptx`, `.ppt`, `.pptm`, `.ppsx`, `.potx`, `.pps`, `.pot`
- **Writes:** deckcraft, pptx, pdf, png, gif
- **Worker id:** `deckcraft`, files in `~/Craft/deckcraft`

### WordCraft

Word processing: documents with tracked changes and comments, opened from and saved as Word too.

- **Use it for:** Letters, reports, contracts: text with styles, comments and tracked changes, including Word files.
- **Use something else for:** A designed page: designcraft. Notes and docs kept in a repo: Markdown in amux's own editor.
- **Opens from Files:** `.wordcraft`, `.docx`, `.odt`, `.rtf`, `.doc`, `.docm`, `.dotx`
- **Writes:** docx, odt, rtf, pdf, html, md
- **Worker id:** `wordcraft`, files in `~/Craft/wordcraft`

### GridCraft

Spreadsheets: formulas and charts, opened from and saved as Excel and CSV too.

- **Use it for:** Spreadsheets with formulas, charts and several sheets, including Excel files; looking through a CSV.
- **Use something else for:** Millions of rows, or data a program will read: a database or a script.
- **Opens from Files:** `.gridcraft`, `.xlsx`, `.xls`, `.csv`, `.tsv`, `.xlsm`, `.xlsb`, `.ods`
- **Writes:** xlsx, csv, tsv, html, pdf
- **Worker id:** `gridcraft`, files in `~/Craft/gridcraft`

### PdfCraft

PDF reading and editing: annotations, comments, forms and signatures.

- **Use it for:** Existing PDFs: read, comment, fill in, sign, redact, combine, split, recognize scanned text.
- **Use something else for:** Making a new document: wordcraft or designcraft, then export PDF. Sending a document to other people to sign: Signatures, which is part of amux.
- **Opens from Files:** `.pdfcraft`, `.pdf`
- **Writes:** pdf, png, jpg
- **Worker id:** `pdfcraft`, files in `~/Craft/pdfcraft`

## Design

### FigCraft

Interface design and prototyping: frames, components, auto layout, click-through prototypes, code export.

- **Use it for:** Screens for an app or website, clickable prototypes, component sets, reading a Figma or Sketch file.
- **Use something else for:** A logo or icon: vectorcraft. A printed page: designcraft. A slide deck: deckcraft.
- **Opens from Files:** `.figcraft`, `.fig`, `.sketch`, `.xd`
- **Writes:** figcraft, fig, svg, png, jpg, webp, pdf
- **Worker id:** `figcraft`, files in `~/Craft/figcraft`

### VectorCraft

Vector art: logos, icons and illustrations, exported as SVG, PDF and PNG.

- **Use it for:** Logos, icons, illustrations, diagrams, one-page art that must stay sharp at any size.
- **Use something else for:** Several pages of flowing text: designcraft or wordcraft. Retouching a photo: photocraft. Anything that moves: anicraft or effectcraft.
- **Opens from Files:** `.vectorcraft`, `.svg`, `.ai`
- **Writes:** vectorcraft, svg, pdf, png
- **Know first:** Its program is the largest (about 200 MB), so the first open is the slowest.
- **Worker id:** `vectorcraft`, files in `~/Craft/vectorcraft`

### DesignCraft

Page and print layout: posters, one-pagers, letterhead, exported as PDF.

- **Use it for:** Posters, flyers, brochures, magazines and letterhead: multi-page layout with master pages and print-ready PDF.
- **Use something else for:** A plain letter or report: wordcraft. One piece of vector art: vectorcraft. Changing an existing PDF: pdfcraft.
- **Opens from Files:** `.designcraft`, `.idml`, `.indd`
- **Writes:** designcraft, idml, pdf, png
- **Worker id:** `designcraft`, files in `~/Craft/designcraft`

## Pictures

### PhotoCraft

Photo editing: layers, masks and adjustments, opened from Photoshop files too.

- **Use it for:** Pictures made of pixels: retouch, cut out, combine, resize, layers and masks, Photoshop files.
- **Use something else for:** Light and color on raw camera files, or many photos at once: lightcraft. Shapes and logos: vectorcraft.
- **Opens from Files:** `.pcraft`, `.photocraft`, `.psd`, `.psb`, `.jpg`, `.jpeg`, `.png`, `.webp`
- **Writes:** pcraft, psd, png, jpg, webp, tif, exr
- **Worker id:** `photocraft`, files in `~/Craft/photocraft`

### LightCraft

Non-destructive photo development from raw files.

- **Use it for:** Developing camera photos: exposure, color, crop and noise on raw files, many at a time, never changing the original.
- **Use something else for:** Layers, cut-outs or combining pictures: photocraft.
- **Opens from Files:** `.lightcraft`, `.dng`
- **Writes:** jpg, png, tif, webp, avif, psd, dng
- **Know first:** It keeps a photo library rather than one document, so there is no project file to open.
- **Worker id:** `lightcraft`, files in `~/Craft/lightcraft`

## Video and animation

### AniCraft

2D animation: drawn frames, tweens, bones, a camera and sound on a timeline.

- **Use it for:** Drawn 2D animation: characters, cartoons, explainers, banner animation, frame by frame or with tweens and bones. Opens Adobe Animate .fla files.
- **Use something else for:** Animated titles, logos and compositing over footage: effectcraft. Cutting clips together: filmcraft. 3D: blender.
- **Opens from Files:** `.anicraft`, `.fla`
- **Writes:** anicraft, gif, png frames, svg, lottie, html, mp4 and webm (workers)
- **Know first:** Video export needs a worker: the tab exports GIF, PNG frames and HTML. An .xfl folder cannot be opened in the tab; open its .fla.
- **Worker id:** `anicraft`, files in `~/Craft/anicraft`

### EffectCraft

Motion graphics and compositing: animated logos and lower thirds, exported as Lottie and video.

- **Use it for:** Animated logos, titles, lower thirds, transitions and compositing in layers, with effects and expressions.
- **Use something else for:** Characters drawn frame by frame: anicraft. Cutting a film from clips: filmcraft. A still image: photocraft or vectorcraft.
- **Opens from Files:** `.ecproj`, `.ecprojx`, `.effectcraft`, `.lottie`
- **Writes:** ecproj, mp4, webm, mov, gif, png
- **Worker id:** `effectcraft`, files in `~/Craft/effectcraft`

### FilmCraft

Nonlinear video editing: a multi-track timeline with keyframes, exported as MP4, WebM and ProRes.

- **Use it for:** Editing video: cut, order and caption clips on a multi-track timeline with sound.
- **Use something else for:** Making the moving graphics themselves: effectcraft or anicraft. Sound alone: soundcraft.
- **Opens from Files:** `.fcproj`, `.filmcraft`
- **Writes:** fcproj, mp4, mov, gif, wav, mp3
- **Know first:** A project points at its clips by path; the tab cannot read clips that sit beside it, so they show as missing. A worker can.
- **Worker id:** `filmcraft`, files in `~/Craft/filmcraft`

## Sound

### SoundCraft

A digital audio workstation: record, arrange and mix.

- **Use it for:** Recording, cleaning, arranging and mixing voice or sound on tracks: podcasts, voice-over, film sound.
- **Use something else for:** Making beats or music from patterns and synths: loopcraft. Sound under a picture edit: filmcraft.
- **Opens from Files:** `.scraft`, `.scraftz`, `.soundcraft`, `.wav`
- **Writes:** scraft, wav
- **Know first:** A session keeps its recordings in a folder beside it, which the tab cannot read, so clips show as media offline. A worker can.
- **Worker id:** `soundcraft`, files in `~/Craft/soundcraft`

### LoopCraft

Music production and beat making.

- **Use it for:** Making music: beats, loops, patterns, synths, MIDI, whole songs.
- **Use something else for:** Recording or mixing real audio: soundcraft.
- **Opens from Files:** `.loopproj`, `.loopcraft`
- **Writes:** loopproj, wav, flac, mp3, mid
- **Know first:** For workers only so far: its browser build has no open or save, so a .loopproj opened in the tab is not shown.
- **Worker id:** `loopcraft`, files in `~/Craft/loopcraft`

## 3D

### Blender

3D modeling, sculpting, animation and rendering: the full desktop app from blender.org. Workers can run it headless (blender -b) for renders and scripted scenes.

- **Use it for:** 3D: modeling, sculpting, rigging, animation, simulation and rendering.
- **Use something else for:** Flat drawings to scale: cadcraft. 2D animation: anicraft.
- **Opens from Files:** none
- **Writes:** blend, png, mp4, glb, obj, stl
- **Know first:** Runs on the computer, not in the tab. Workers run it with -b.
- **Worker id:** `blender`, files in `~/Craft/blender`

## Technical, materials and research

### CADCraft

Computer-aided design and drafting, opened from DXF too.

- **Use it for:** Drawings to scale: floor plans, parts, DXF and DWG files, dimensions.
- **Use something else for:** A solid 3D model or a render: blender. An illustration that need not be to scale: vectorcraft.
- **Opens from Files:** `.cadcraft`, `.dxf`, `.dwg`
- **Writes:** dxf, dwg, svg, png, pdf
- **Worker id:** `cadcraft`, files in `~/Craft/cadcraft`

### MaterialCraft

Node-based material design for 3D.

- **Use it for:** Surfaces for 3D built from nodes: metal, wood, fabric, with maps for any engine.
- **Use something else for:** Painting on one model: texturecraft. Modeling: blender.
- **Opens from Files:** `.mcraft`, `.materialcraft`, `.mcmat`
- **Writes:** mcraft, sbs, mcmat, png maps, materialx
- **Know first:** Its first screen takes several seconds to draw.
- **Worker id:** `materialcraft`, files in `~/Craft/materialcraft`

### TextureCraft

3D texture painting.

- **Use it for:** Painting color, wear and detail straight onto a 3D model.
- **Use something else for:** A repeating surface: materialcraft. Making the model: blender.
- **Opens from Files:** `.tcraft`, `.texturecraft`
- **Writes:** tcraft, png maps
- **Worker id:** `texturecraft`, files in `~/Craft/texturecraft`

### Craft Anything

Study how any program, app, website or file works (Ghidra in Deep mode, Electron and app-bundle mapping, evidence for every answer), then rebuild it. A tool for workers, not a file editor.

- **Use it for:** Finding out how a program, app, site or file works, with evidence, and rebuilding it.
- **Use something else for:** Making or editing a file: the app for that kind of file.
- **Opens from Files:** none
- **Writes:** reports
- **Know first:** For workers only: it edits no files, so it has no tab.
- **Worker id:** `craft-anything`, files in `~/Craft/craft-anything`
