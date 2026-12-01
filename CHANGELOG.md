# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

First public version. It is not yet tagged.

### Added

- `calculix-mcp`, a Model Context Protocol server with 20 tools:
  - Decks: `inp_inspect`, `inp_cards`, `inp_consolidate`, `inp_edit`, which follow the whole `*INCLUDE` tree and write edits to new files with a diff.
  - Geometry and meshing through CalculiX GraphiX: `cgx_run_batch`, `cgx_help`.
  - Mesh: `mesh_check`, `mesh_select`, `mesh_contact_pairs`.
  - Solving: `ccx_solve`, `ccx_job_status`, `ccx_job_cancel`, `ccx_job_list`, `ccx_diagnose`, with stock CalculiX or CalculiX MultiSolver and its JSON telemetry.
  - Results: `frd_summary`, `frd_sets`, `frd_query_set`, with exact values and node ids from ASCII or binary `.frd` files.
  - Setup: `models_folder`, and `server_status`, which reports the server version, the configured solvers and CalculiX GraphiX, and the models folder.
  - Reference: `inp_card_help`, which looks up any CalculiX keyword card in a reference generated from the CalculiX 2.24 manual.
- A safety model: the server is confined to the models folder, has no shell, clears the solver's environment, runs each solve in its own directory and cleans up the solver's whole process group.
- `cgx-core`, the library: a lazy `.frd` index, an `.inp` parser and card editor, mesh checks, face selection, contact search and `.sta`/`.cvg` convergence diagnosis.
- `cgx-top`, a terminal dashboard and command-line tool for results and decks.
- CI on Linux x86_64 and arm64, macOS and Windows, plus an end-to-end solve with CalculiX MultiSolver and with stock ccx.

### Fixed

- `frd_query_set` now repeats that modal stress and displacement amplitudes are normalised, as `frd_summary` already did.
- `ccx_diagnose` gives advice for every verdict; linear, smooth and no-data runs no longer return an empty `advice`.
- `cgx_run_batch` leaves the cgx start banner out of `output_tail`.

[Unreleased]: https://github.com/carlomontec/calculix-mcp-rs/commits/main
