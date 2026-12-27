# Plans

Plans, research notes and discussions, with each one's status as of 2026-12-01. A plan
records intent at the time it was written. When a plan and the code disagree, the code
is right (AGENTS.md "Source Of Truth").

Plans written before the GPUI cutover (#165, the removal of React and Tauri) name files that
no longer exist: `src/components/*.tsx`, `src/modules/*.ts`, `src-tauri/`. Map the area to its
current files with `docs/codemap.md`.

| Status | Meaning |
|---|---|
| **done** | Built and merged. Read it only for why something is the way it is. |
| **active** | Work remains. The file names what is open. |
| **reference** | A living document that is still kept up to date. |
| **discussion** | Ideas or research. Nothing is built and nothing is scheduled. |
| **rejected** | Evaluated and decided against. |

| Plan | Status | What remains / note |
|---|---|---|
| `darkroom/` (00–04, mockups) | done | Slices 1–8 are done. Increments 1–2 are done; increment 3 was decided against. Open: the Phase 2 `wgpu` gate (`00-status.md`), with its exit criteria unmet. Paths are pre-cutover. |
| `raw-foundation/` (00–04, mockups) | done | Slices 1–9 are done (`00-status.md`). Paths are pre-cutover. |
| `lens-corrections/00-plan.md` | active | Slice 1 is done. The plan calls slices 2–3 "built, not committed", but `lens: { builtin }` is now in `model/editing.rs` and the lens pass is in `core/plugins/edit/`. Slice 4 (default for new edits) is open. |
| `chairframe.md` | done | Publishing to ChairFrame-Server frames, which replaced the EO1 module. How it works now: `docs/chairframe.md`. Its server requests are in ChairFrame-Server `docs/chairphoto.md`. |
| `gpui/parity.md` | reference | One row per React file → its GPUI port and status. It is 3.7k lines: grep the inventory for the file or area rather than reading it whole. |
| `gpui/shell-apis.md` | done | Research behind the shipped shell (#96). |
| `gpui/map.md` | done | Research behind the Map module (#116; built in #119). |
| `gpui/tag-graph.md` | done | Research behind the Tag graph (#117; built in #121, Communities only). |
| `burst-merge.md` | active | Five commits that make RAW engine 3's burst merge safer, left out of #278: too little gain in low light. Only on the branch `rawdev/burst`. |
| `eye-evaluation.md` | rejected | Do not adopt Eye. Its list of culling signals is still a useful reference. |
| `develop-concepts.md` | discussion | Three new Develop interaction models (2026-10-21). |
| `tagging-concepts.md` | discussion | Three new tagging concepts. The owner picked B, Piles. |
| `piles-implementation.md` | discussion | How to build Piles (2026-10-21). |
| `photo-identity.md` | discussion | A content-derived identity across machines and cards. |
| `laptop-checkout.md` | discussion | Taking library photos to the laptop and bringing changes back. |
| `content-credentials.md` | discussion | C2PA / Content Credentials. Its facts are unverified. |
| `other-platforms.md` | discussion | Windows and macOS builds. Nothing is planned. |

When a plan's status changes, update its row here. A plan that is done stays in place as the
record.
