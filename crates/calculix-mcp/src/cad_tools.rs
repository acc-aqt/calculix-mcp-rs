// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! `cad_mesh`: mesh one solid STEP part with Gmsh into a CalculiX include file.
//!
//! The STEP file is copied into a private run directory, where a generated `.geo` script loads it
//! through OpenCASCADE and `gmsh -3` writes a `.msh` (4.1, ASCII). Gmsh runs as a separate process
//! and is never linked. The `.msh` is converted by [`crate::gmsh_msh`].

use crate::error::ToolError;
use crate::gmsh_msh;
use crate::jobs::{exit_parts, isolated_command};
use crate::mesh_tools::{summarize, MeshSummary};
use crate::occ_face::{self, Surface};
use crate::paths::Roots;
use crate::runs::{self, new_run_dir, Waited};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_S: u64 = 600;
const STEP_NAME: &str = "part.step";
const GEO_NAME: &str = "mesh.geo";
const MSH_NAME: &str = "mesh.msh";
/// One line per CAD surface from Gmsh: tag, area, centroid x y z (OpenCASCADE's values).
const FACES_NAME: &str = "faces.txt";
/// The surface numbers of the faces made by cut planes, one per line (only written when the part is cut).
const CUT_FACES_NAME: &str = "cut_faces.txt";
/// Starts every Gmsh error about the cut planes, so that [`refused_cut`] can tell them from Gmsh failures.
const CUT_REFUSED: &str = "refused cut_planes";
const MAX_LOG_LINES: usize = 20;

/// The configured Gmsh binary and the limits of a run.
#[derive(Debug, Clone)]
pub struct GmshConfig {
    pub binary: PathBuf,
    pub env_passthrough: Vec<String>,
    /// Time between SIGTERM and SIGKILL when a run is stopped
    pub grace: Duration,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CadMeshIn {
    /// STEP file (.step or .stp) with exactly one solid
    pub step_path: String,
    /// Include file to write (.inp): *NODE (NSET=Nall), *ELEMENT, TYPE=C3D10, ELSET=Eall, and per CAD
    /// face n a node set N_F<n> and an element-face surface S_F<n>
    pub output_path: String,
    /// Target element size in mm (the STEP file's coordinates are converted to mm)
    pub size: f64,
    /// Smallest element size in mm (default 0)
    pub min_size: Option<f64>,
    /// Largest element size in mm (default: size)
    pub max_size: Option<f64>,
    /// Replace an existing output file (default false)
    #[serde(default)]
    pub overwrite: bool,
    /// Stop Gmsh after this many seconds (default 600, max 3600)
    pub timeout_s: Option<u64>,
    /// Straight-sided C3D10: mid-side nodes at edge midpoints instead of on the curved CAD surface (Gmsh's
    /// Mesh.SecondOrderLinear). Use it when Gmsh warns of negative Jacobians on a thin curved part (default false)
    #[serde(default)]
    pub straight_sided: bool,
    /// Cut the part along these planes before meshing and mesh only what is left, for a half or quarter symmetry model.
    /// Each plane keeps the side its normal points away from. Whether the loads and the response are symmetric is the
    /// modeller's call; cad_mesh does not check it. Face numbers differ from the uncut part: pick faces from this run's table
    #[serde(default)]
    pub cut_planes: Vec<CutPlane>,
}

/// A plane to cut the part along: the part on the side the normal points away from is kept.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CutPlane {
    /// mm, any point on the plane
    pub point: [f64; 3],
    /// Points out of the kept part, towards the side that is removed; any length but zero
    pub normal: [f64; 3],
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CadMeshOut {
    /// Relative to the server root; Gmsh's script, log and .msh are kept there
    pub run_dir: String,
    /// The include file written: node and element counts, element types, bounding box (mm) and sets
    pub mesh: MeshSummary,
    /// One row per CAD face n, named F<n> like its sets N_F<n> and S_F<n>
    pub faces: Vec<FaceRow>,
    /// Gmsh's warning lines (at most 20)
    pub gmsh_warnings: Vec<String>,
    /// What to do about the warnings, when Gmsh reports elements with a negative Jacobian
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub elapsed_s: f64,
    pub next: String,
}

/// A CAD face: its surface type from OpenCASCADE and where it is.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FaceRow {
    /// F<n>, the OpenCASCADE surface number; the same for the same STEP file at any mesh size
    pub name: String,
    /// plane | cylinder | cone | sphere | torus | other (OpenCASCADE's surface type)
    pub surface_type: String,
    /// The face was made by one of cut_planes (only shown when true)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
    /// mm^2, of the CAD face (OpenCASCADE)
    pub area: f64,
    /// mm, of the CAD face (OpenCASCADE)
    pub centroid: [f64; 3],
    /// Planes only: unit normal pointing out of the part (from the mesh faces of S_F<n>)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal: Option<[f64; 3]>,
    /// Cylinders only: the axis (OpenCASCADE), as the point on it nearest the centroid and a unit direction
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis: Option<Axis>,
    /// Cylinders only: mm (OpenCASCADE)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<f64>,
    /// Mesh nodes on the face (the size of N_F<n>)
    pub nodes: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Axis {
    pub point: [f64; 3],
    pub direction: [f64; 3],
}

/// Element sizes in mm, checked: 0 <= min <= size <= max.
#[derive(Debug, Clone, Copy)]
struct Sizes {
    size: f64,
    min: f64,
    max: f64,
}

fn sizes(p: &CadMeshIn) -> Result<Sizes, ToolError> {
    let (size, min, max) = (p.size, p.min_size.unwrap_or(0.0), p.max_size.unwrap_or(p.size));
    if !(size.is_finite() && size > 0.0) {
        return Err(ToolError::invalid(format!("size must be a positive number of mm, got {}", size)));
    }
    if !(min.is_finite() && max.is_finite() && 0.0 <= min && min <= size && size <= max) {
        return Err(ToolError::invalid(format!(
            "sizes must satisfy 0 <= min_size <= size <= max_size, got {} <= {} <= {}",
            min, size, max
        )));
    }
    Ok(Sizes { size, min, max })
}

/// The cut planes with finite points and unit normals.
fn cut_planes(p: &CadMeshIn) -> Result<Vec<CutPlane>, ToolError> {
    let mut planes = Vec::new();
    for (i, c) in p.cut_planes.iter().enumerate() {
        let len = c.normal.iter().map(|x| x * x).sum::<f64>().sqrt();
        if !c.point.iter().all(|x| x.is_finite()) {
            return Err(ToolError::invalid(format!(
                "cut_planes[{}].point must be three finite numbers, got {:?}",
                i, c.point
            )));
        }
        if !(len.is_finite() && len > 1e-12) {
            return Err(ToolError::invalid(format!(
                "cut_planes[{}].normal must be a non-zero vector, got {:?}",
                i, c.normal
            )));
        }
        planes.push(CutPlane {
            point: c.point,
            normal: c.normal.map(|x| x / len),
        });
    }
    Ok(planes)
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// Two unit vectors spanning the plane with unit normal `n`, built from the coordinate axis least aligned with `n`, so
/// that a normal along a coordinate axis gives exact coordinate axes.
fn in_plane_axes(n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let a = n.map(f64::abs);
    let k = if a[0] <= a[1] && a[0] <= a[2] {
        0
    } else if a[1] <= a[2] {
        1
    } else {
        2
    };
    let mut axis = [0.0; 3];
    axis[k] = 1.0;
    let u = cross(n, axis);
    let u = u.map(|x| x / norm(u));
    (u, cross(n, u))
}

/// The Gmsh lines that add to `tools[]` a square in `plane`, centred on its point, with half-width `L` reaching past the
/// part's bounding box `bb[]`.
fn cut_square(plane: &CutPlane) -> String {
    let p = plane.point;
    let (u, v) = in_plane_axes(plane.normal);
    let corner = |name: &str, su: f64, sv: f64| {
        let c = [0, 1, 2].map(|k| format!("p[{k}] + L*({:?}) + L*({:?})", su * u[k], sv * v[k]));
        format!("{name} = newp; Point({name}) = {{{}, {}, {}}};\n", c[0], c[1], c[2])
    };
    let corners: String = [("c0", -1.0, -1.0), ("c1", 1.0, -1.0), ("c2", 1.0, 1.0), ("c3", -1.0, 1.0)]
        .iter()
        .map(|(name, su, sv)| corner(name, *su, *sv))
        .collect();
    format!(
        r#"p[] = {{{:?}, {:?}, {:?}}};
L = 1 + Sqrt((bb[3]-bb[0])^2 + (bb[4]-bb[1])^2 + (bb[5]-bb[2])^2) + Sqrt((p[0]-(bb[0]+bb[3])/2)^2 + (p[1]-(bb[1]+bb[4])/2)^2 + (p[2]-(bb[2]+bb[5])/2)^2);
{corners}l0 = newl; Line(l0) = {{c0, c1}};
l1 = newl; Line(l1) = {{c1, c2}};
l2 = newl; Line(l2) = {{c2, c3}};
l3 = newl; Line(l3) = {{c3, c0}};
loop = newcl; Curve Loop(loop) = {{l0, l1, l2, l3}};
square = news; Plane Surface(square) = {{loop}};
tools[] += square;
"#,
        p[0], p[1], p[2]
    )
}

/// The Gmsh lines that cut the part along all `planes` at once and keep the piece behind every normal. The part is split by
/// squares in the planes (BooleanFragments), each piece is kept or removed by the side its centre of mass is on, the faces
/// shared by the kept piece and a removed one (the cut faces) are written to `cut_faces.txt`, and the removed pieces and the
/// squares' leftovers are deleted. Stops with a `refused cut_planes` error when no piece is kept, a plane has no piece in front
/// of it (it misses the part) or more than one piece is kept.
fn cut_script(planes: &[CutPlane]) -> String {
    let squares: String = planes.iter().map(cut_square).collect();
    let zero_counts: String = (0..planes.len()).map(|i| format!("front_{i} = 0;\n")).collect();
    let sides: String = planes
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let ([px, py, pz], [nx, ny, nz]) = (c.point, c.normal);
            format!(
                "  If ((com[0] - ({px:?}))*({nx:?}) + (com[1] - ({py:?}))*({ny:?}) + (com[2] - ({pz:?}))*({nz:?}) > 0)\n    front_{i} += 1;\n    If (first < 0)\n      first = {i};\n    EndIf\n  EndIf\n"
            )
        })
        .collect();
    let misses: String = (0..planes.len())
        .map(|i| {
            format!(
                "If (front_{i} == 0)\n  Error(\"{CUT_REFUSED}[{i}]: it misses the part, all of which lies on the kept side (the one the normal points away from)\");\n  Exit;\nEndIf\n"
            )
        })
        .collect();
    format!(
        r#"bb[] = BoundingBox Volume{{volumes[0]}};
tools[] = {{}};
{squares}BooleanFragments{{ Volume{{volumes[]}}; Delete; }}{{ Surface{{tools[]}}; Delete; }}
pieces[] = Volume{{:}};
kept[] = {{}};
removed[] = {{}};
last = -1;
{zero_counts}For k In {{0:#pieces[]-1}}
  com[] = CenterOfMass Volume{{pieces[k]}};
  first = -1;
{sides}  If (first < 0)
    kept[] += pieces[k];
  Else
    removed[] += pieces[k];
    last = Max(last, first);
  EndIf
EndFor
If (#kept[] == 0)
  Error("{CUT_REFUSED}[%g]: it removes all of the part, which lies on the side the normal points to", last);
  Exit;
EndIf
{misses}If (#kept[] != 1)
  Error("{CUT_REFUSED}: they leave %g separate solids; cad_mesh meshes exactly one solid", #kept[]);
  Exit;
EndIf
kept_faces[] = Abs(Boundary{{ Volume{{kept[]}}; }});
removed_faces[] = Abs(Boundary{{ Volume{{removed[]}}; }});
For a In {{0:#kept_faces[]-1}}
  For b In {{0:#removed_faces[]-1}}
    If (kept_faces[a] == removed_faces[b])
      Printf("%g", kept_faces[a]) >> "{CUT_FACES_NAME}";
    EndIf
  EndFor
EndFor
Recursive Delete {{ Volume{{removed[]}}; }}
leftover[] = Surface{{:}};
leftover[] -= kept_faces[];
If (#leftover[] > 0)
  Recursive Delete {{ Surface{{leftover[]}}; }}
EndIf
volumes[] = kept[];
"#
    )
}

// The Gmsh script: load the STEP file in mm, stop unless it holds exactly one solid, one physical group per CAD surface (numbered as
/// the surface) and one for the volume, element sizes, second order (curved or straight-sided). For the face table it also writes each surface's area and
/// centroid to `faces.txt` and each face alone (a copy, deleted again) to `face_<n>.brep`, which names its surface type.
fn geo_script(Sizes { size, min, max }: Sizes, straight_sided: bool, planes: &[CutPlane]) -> String {
    let second_order_linear = u8::from(straight_sided);
    let cuts = if planes.is_empty() { String::new() } else { cut_script(planes) };
    format!(
        r#"SetFactory("OpenCASCADE");
Geometry.OCCTargetUnit = "MM";
Merge "{STEP_NAME}";
volumes[] = Volume{{:}};
If (#volumes[] != 1)
  Error("the STEP file has %g solids; cad_mesh meshes exactly one solid", #volumes[]);
  Exit;
EndIf
{cuts}Physical Volume(1) = {{volumes[]}};
surfaces[] = Surface{{:}};
For i In {{0:#surfaces[]-1}}
  Physical Surface(surfaces[i]) = {{surfaces[i]}};
EndFor
Geometry.OCCExportOnlyVisible = 1;
For i In {{0:#surfaces[]-1}}
  s = surfaces[i];
  area = Mass Surface{{s}};
  c[] = CenterOfMass Surface{{s}};
  Printf("%g %.17g %.17g %.17g %.17g", s, area, c[0], c[1], c[2]) >> "{FACES_NAME}";
  copy[] = Translate {{0, 0, 0}} {{ Duplicata {{ Surface{{s}}; }} }};
  Hide {{:}}
  Show {{ Surface{{copy[0]}}; }}
  Save Sprintf("face_%g.brep", s);
  Recursive Delete {{ Surface{{copy[0]}}; }}
EndFor
Show {{:}}
MeshSize{{ PointsOf{{ Volume{{:}}; }} }} = {size};
Mesh.MeshSizeMin = {min};
Mesh.MeshSizeMax = {max};
Mesh.ElementOrder = 2;
Mesh.SecondOrderLinear = {second_order_linear};
Mesh.Binary = 0;
Mesh.MshFileVersion = 4.1;
"#
    )
}

/// A staged run: the STEP copy and the script in a fresh run directory.
struct Staged {
    run_dir: PathBuf,
    output: PathBuf,
    header: String,
    straight_sided: bool,
}

fn stage(roots: &Roots, p: &CadMeshIn, sizes: Sizes, cut_planes: Vec<CutPlane>) -> Result<Staged, ToolError> {
    let step = roots.existing(&p.step_path, &["step", "stp"])?;
    let output = roots.creatable(&p.output_path, &["inp"])?;
    if output.exists() && !p.overwrite {
        return Err(
            ToolError::new("RESULTS_EXIST", format!("{} already exists", roots.display(&output))).hint("Pass overwrite=true or choose another output_path.")
        );
    }
    let (_, run_dir) = new_run_dir(roots.first(), "gmsh")?;
    std::fs::copy(&step, run_dir.join(STEP_NAME)).map_err(|e| ToolError::internal(format!("copy {}: {}", roots.display(&step), e)))?;
    std::fs::write(run_dir.join(GEO_NAME), geo_script(sizes, p.straight_sided, &cut_planes)).map_err(ToolError::internal)?;
    let mut header = format!(
        "cad_mesh: {} meshed with Gmsh, size {} mm (min {}, max {}); coordinates in mm",
        roots.display(&step),
        sizes.size,
        sizes.min,
        sizes.max
    );
    for c in &cut_planes {
        header.push_str(&format!(
            "; cut by the plane through {:?} with normal {:?}, kept behind the normal",
            c.point, c.normal
        ));
    }
    Ok(Staged {
        run_dir,
        output,
        header,
        straight_sided: p.straight_sided,
    })
}

/// Gmsh log lines that start with `prefix` ("Warning" or "Error").
fn log_lines(run_dir: &Path, prefix: &str) -> Vec<String> {
    let log = std::fs::read_to_string(run_dir.join("gmsh.log")).unwrap_or_default();
    log.lines()
        .filter(|l| l.starts_with(prefix))
        .take(MAX_LOG_LINES)
        .map(|l| l.trim().chars().take(300).collect())
        .collect()
}

fn failed(roots: &Roots, run_dir: &Path, why: String) -> ToolError {
    let errors = log_lines(run_dir, "Error");
    let detail = if errors.is_empty() {
        String::new()
    } else {
        format!(": {}", errors.join(" | "))
    };
    ToolError::new("GMSH_FAILED", format!("{}{}", why, detail)).hint(format!("Gmsh's script and full log are in {}.", roots.display(run_dir)))
}

/// Run `gmsh -3` on the staged script and wait for it, killing its process group on timeout.
async fn execute(roots: &Roots, cfg: &GmshConfig, run_dir: &Path, timeout: Duration) -> Result<(), ToolError> {
    let log = std::fs::File::create(run_dir.join("gmsh.log")).map_err(ToolError::internal)?;
    let log_err = log.try_clone().map_err(ToolError::internal)?;
    let mut cmd = isolated_command(&cfg.binary, run_dir, &run_dir.join("tmp"), &[], &cfg.env_passthrough);
    cmd.args(["-3", GEO_NAME, "-o", MSH_NAME]).stdout(log).stderr(log_err);
    let child = cmd
        .spawn()
        .map_err(|e| ToolError::new("GMSH_FAILED", format!("cannot start {}: {}", cfg.binary.display(), e)))?;
    match runs::wait_or_stop(child, timeout, cfg.grace, std::future::pending::<Infallible>()).await {
        Waited::Exited(Ok(status)) => match exit_parts(status) {
            (Some(0), None) => Ok(()),
            (_, Some(sig)) => Err(failed(roots, run_dir, format!("Gmsh was killed by signal {}", sig))),
            (code, None) => Err(failed(roots, run_dir, format!("Gmsh exited with {}", code.unwrap_or(-1)))),
        },
        Waited::Exited(Err(e)) => Err(ToolError::internal(format!("waiting for Gmsh: {}", e))),
        Waited::Stopped(never, _) => match never {},
        Waited::TimedOut(_) => Err(
            failed(roots, run_dir, format!("Gmsh did not finish within {} s", timeout.as_secs())).hint(format!(
                "Raise timeout_s or use a larger size. Gmsh's script and full log are in {}.",
                roots.display(run_dir)
            )),
        ),
    }
}

/// Gmsh stopping on one of our cut-plane checks is a bad argument, not a Gmsh failure.
fn refused_cut(e: ToolError) -> ToolError {
    if e.code == "GMSH_FAILED" && e.message.contains(CUT_REFUSED) {
        ToolError { code: "INVALID_ARGUMENT", ..e }.hint("Check the plane's point and normal: the part is kept on the side the normal points away from.")
    } else {
        e
    }
}

/// Convert the `.msh`, write the include file and summarise it.
fn finish(roots: &Roots, s: &Staged, elapsed: Duration) -> Result<CadMeshOut, ToolError> {
    let text = std::fs::read_to_string(s.run_dir.join(MSH_NAME)).map_err(|e| failed(roots, &s.run_dir, format!("Gmsh wrote no mesh: {}", e)))?;
    let msh = gmsh_msh::parse(&text).map_err(|e| failed(roots, &s.run_dir, e))?;
    let include = gmsh_msh::to_include(&msh, &s.header).map_err(|e| failed(roots, &s.run_dir, e))?;
    std::fs::write(&s.output, include).map_err(|e| ToolError::internal(format!("write {}: {}", roots.display(&s.output), e)))?;
    let mesh = summarize(roots, &s.output);
    let faces = face_table(&s.run_dir, &s.output).map_err(|e| failed(roots, &s.run_dir, e))?;
    let next = format!(
        "Write a deck that includes {} (*INCLUDE, INPUT=...) with *MATERIAL and *SOLID SECTION, ELSET=Eall, then call mesh_check on the deck. Lengths are in mm.",
        mesh.file
    );
    let gmsh_warnings = log_lines(&s.run_dir, "Warning");
    let hint = jacobian_hint(&gmsh_warnings, s.straight_sided);
    Ok(CadMeshOut {
        run_dir: roots.display(&s.run_dir),
        mesh,
        faces,
        gmsh_warnings,
        hint,
        elapsed_s: (elapsed.as_secs_f64() * 1000.0).round() / 1000.0,
        next,
    })
}

/// Gmsh warns "N elements with jac. < 0" when curved mid-side nodes fold an element; ccx may then stop with a nonpositive Jacobian.
fn jacobian_hint(warnings: &[String], straight_sided: bool) -> Option<String> {
    let negative = |w: &String| {
        let w = w.to_lowercase();
        w.contains("jac") && (w.contains("< 0") || w.contains("negative") || w.contains("invalid"))
    };
    if !warnings.iter().any(negative) {
        return None;
    }
    Some(if straight_sided {
        "Gmsh reports elements with a negative Jacobian although they are straight-sided; try a smaller size.".into()
    } else {
        "Gmsh reports curved elements with a negative Jacobian, which ccx may reject (nonpositive jacobian). Re-run with straight_sided=true \
         (mid-side nodes at edge midpoints; overwrite=true to replace this file), or try another size."
            .into()
    })
}

/// `x` rounded to `decimals` places, to drop floating-point noise such as 299.99999999999994 (and -0).
fn rounded(x: f64, decimals: i32) -> f64 {
    let scale = 10f64.powi(decimals);
    (x * scale).round() / scale + 0.0
}

/// Mean outward unit normal of a surface's mesh faces, weighted by area.
fn mean_normal(faces: &[cgx_core::Face]) -> [f64; 3] {
    let sum = faces.iter().fold([0.0; 3], |acc, f| [0, 1, 2].map(|k| acc[k] + f.area * f.normal[k]));
    let len = sum.iter().map(|x| x * x).sum::<f64>().sqrt();
    sum.map(|x| x / len)
}

/// One row of the face table: OpenCASCADE's area and centroid, the geometry its surface type has (plane: outward normal from
/// the mesh faces of S_F<n>; cylinder: axis and radius) and the node count of N_F<n>.
fn face_row(m: &cgx_core::InpMesh, name: String, surface: Surface, area: f64, centroid: [f64; 3]) -> FaceRow {
    let centroid = centroid.map(|x| rounded(x, 6));
    let nodes = m.sets.get(&format!("N_{}", name)).map_or(0, |s| s.node_ids.len());
    let mut row = FaceRow {
        surface_type: surface.kind().into(),
        cut: false,
        area: rounded(area, 6),
        centroid,
        normal: None,
        axis: None,
        radius: None,
        nodes,
        name,
    };
    match surface {
        Surface::Plane => {
            let faces = cgx_core::faces_of_surface(m, &format!("S_{}", row.name)).unwrap_or_default();
            row.normal = (!faces.is_empty()).then(|| mean_normal(&faces).map(|x| rounded(x, 9)));
        }
        Surface::Cylinder { origin, axis, radius } => {
            let along: f64 = (0..3).map(|k| (centroid[k] - origin[k]) * axis[k]).sum();
            row.axis = Some(Axis {
                point: [0, 1, 2].map(|k| rounded(origin[k] + along * axis[k], 6)),
                direction: axis.map(|x| rounded(x, 9)),
            });
            row.radius = Some(rounded(radius, 6));
        }
        _ => {}
    }
    row
}

/// The face table: Gmsh's per-face area, centroid and BREP from the run directory, outward normals
/// and node counts from the include file written.
fn face_table(run_dir: &Path, include: &Path) -> Result<Vec<FaceRow>, String> {
    let text = std::fs::read_to_string(run_dir.join(FACES_NAME)).map_err(|e| format!("Gmsh wrote no {}: {}", FACES_NAME, e))?;
    let cut_faces = std::fs::read_to_string(run_dir.join(CUT_FACES_NAME)).unwrap_or_default();
    let cut_faces: Vec<&str> = cut_faces.split_whitespace().collect();
    let m = cgx_core::read_inp_mesh(include).map_err(|e| format!("cannot read the written mesh: {}", e))?;
    let mut rows = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Vec<f64> = line
            .split_whitespace()
            .map(|t| t.parse::<f64>())
            .collect::<Result<_, _>>()
            .map_err(|_| format!("bad line in {}: {}", FACES_NAME, line))?;
        let [tag, area, cx, cy, cz] = v[..] else {
            return Err(format!("bad line in {}: {}", FACES_NAME, line));
        };
        let name = format!("F{}", tag);
        let brep_name = format!("face_{}.brep", tag);
        let brep = std::fs::read_to_string(run_dir.join(&brep_name)).map_err(|e| format!("Gmsh wrote no {}: {}", brep_name, e))?;
        let surface = occ_face::read(&brep).map_err(|e| format!("{}: {}", brep_name, e))?;
        let mut row = face_row(&m, name, surface, area, [cx, cy, cz]);
        row.cut = cut_faces.contains(&format!("{}", tag).as_str());
        rows.push(row);
    }
    Ok(rows)
}

/// The `cad_mesh` tool: stage, run Gmsh, convert, report.
pub async fn mesh(roots: Arc<Roots>, cfg: Option<Arc<GmshConfig>>, p: CadMeshIn) -> Result<CadMeshOut, ToolError> {
    let cfg = cfg.ok_or_else(|| {
        ToolError::new("TOOL_DISABLED", "no Gmsh binary is configured").hint("Start the server with --gmsh <absolute path to the gmsh binary>.")
    })?;
    let sizes = sizes(&p)?;
    let planes = cut_planes(&p)?;
    let timeout = runs::timeout(p.timeout_s, DEFAULT_TIMEOUT_S)?;
    let started = Instant::now();
    let r = roots.clone();
    let staged = tokio::task::spawn_blocking(move || stage(&r, &p, sizes, planes))
        .await
        .map_err(ToolError::internal)??;
    execute(&roots, &cfg, &staged.run_dir, timeout).await.map_err(refused_cut)?;
    tokio::task::spawn_blocking(move || finish(&roots, &staged, started.elapsed()))
        .await
        .map_err(ToolError::internal)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh_tools::{check, MeshCheckIn};
    use std::path::Path;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/block_hole.step");
    /// Two separate 10 mm cubes.
    /// A 40 x 10 mm block, 5 mm tall for x < 20 and 10 mm tall for x > 20.
    const STEPPED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stepped_block.step");
    const TWO_SOLIDS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/two_blocks.step");
    /// 40 x 30 x 10 mm block minus a 4 mm radius hole through its 10 mm thickness.
    const CAD_VOLUME: f64 = 12000.0 - 160.0 * std::f64::consts::PI;

    fn sandbox(tag: &str) -> (PathBuf, Roots) {
        let dir = std::env::temp_dir().join(format!("calculix-mcp-cad-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let roots = Roots::new(vec![dir.clone()]).unwrap();
        (dir, roots)
    }

    /// A sandbox holding the block-with-hole part as `block_hole.step`.
    fn block_hole_sandbox(tag: &str) -> (PathBuf, Arc<Roots>) {
        let (dir, roots) = sandbox(tag);
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        (dir, Arc::new(roots))
    }

    fn input(size: f64) -> CadMeshIn {
        CadMeshIn {
            step_path: "block_hole.step".into(),
            output_path: "block_hole.inp".into(),
            size,
            min_size: None,
            max_size: None,
            overwrite: false,
            timeout_s: None,
            straight_sided: false,
            cut_planes: Vec::new(),
        }
    }

    /// A stand-in for Gmsh: a shell script with this body.
    fn fake_gmsh(dir: &Path, body: &str) -> Arc<GmshConfig> {
        use std::os::unix::fs::PermissionsExt;
        let binary = dir.join("fake-gmsh.sh");
        std::fs::write(&binary, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        Arc::new(GmshConfig {
            binary,
            env_passthrough: Vec::new(),
            grace: Duration::from_millis(200),
        })
    }

    /// `$GMSH_BIN`, else `gmsh` on the PATH or in the usual install folders. Tests skip without it.
    fn real_gmsh() -> Option<Arc<GmshConfig>> {
        let on_path = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .map(|d| d.join("gmsh"));
        let usual = ["/opt/homebrew/bin/gmsh", "/usr/local/bin/gmsh", "/usr/bin/gmsh"].map(PathBuf::from);
        let found = std::env::var_os("GMSH_BIN")
            .map(PathBuf::from)
            .into_iter()
            .chain(on_path)
            .chain(usual)
            .find(|p| p.is_file());
        if found.is_none() {
            eprintln!("skipped: no gmsh binary (set GMSH_BIN)");
        }
        found.map(|binary| {
            Arc::new(GmshConfig {
                binary,
                env_passthrough: Vec::new(),
                grace: Duration::from_secs(2),
            })
        })
    }

    #[tokio::test]
    async fn without_gmsh_the_tool_is_disabled() {
        let (dir, roots) = sandbox("disabled");
        let e = mesh(Arc::new(roots), None, input(4.0)).await.unwrap_err();
        assert_eq!(e.code, "TOOL_DISABLED");
        assert!(e.hint.unwrap().contains("--gmsh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_block_with_hole_meshes_to_c3d10_that_passes_mesh_check() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("block");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let out = mesh(Arc::new(roots.clone()), Some(cfg), input(4.0)).await.unwrap();

        let m = &out.mesh;
        assert_eq!(m.file, "block_hole.inp");
        assert!(dir.join("block_hole.inp").is_file());
        assert_eq!(m.element_types.keys().collect::<Vec<_>>(), ["C3D10"], "C3D10 only");
        assert!(m.elements > 100, "{} elements", m.elements);
        let eall = m.sets.iter().find(|s| s.name == "EALL" && s.kind == "element").expect("ELSET Eall");
        assert_eq!(eall.size, m.elements, "every element is in Eall");
        let bb = m.bounding_box.as_ref().unwrap();
        for (got, want) in bb.min.iter().chain(&bb.max).zip([0.0, 0.0, 0.0, 40.0, 30.0, 10.0]) {
            assert!((got - want).abs() < 1e-6, "coordinates stay in mm: {:?}", bb);
        }

        let deck = "*INCLUDE, INPUT=block_hole.inp\n*MATERIAL, NAME=STEEL\n*ELASTIC\n210000, 0.3\n*SOLID SECTION, ELSET=Eall, MATERIAL=STEEL\n";
        std::fs::write(dir.join("deck.inp"), deck).unwrap();
        let c = check(&roots, MeshCheckIn { path: "deck.inp".into() }).unwrap();
        assert_eq!(c.verdict, "OK", "{:?} {:?}", c.problems.items, c.notes);
        assert_eq!((c.free_nodes.count, c.quality.non_positive_volume.count, c.parts.count), (0, 0, 1));
        let error = (c.mass.volume - CAD_VOLUME).abs() / CAD_VOLUME;
        eprintln!(
            "block: {} nodes, {} C3D10, volume {:.2} vs CAD {:.2}, gmsh warnings {:?}",
            m.nodes, m.elements, c.mass.volume, CAD_VOLUME, out.gmsh_warnings
        );
        assert!(error < 0.01, "mesh volume {} vs CAD {} ({:.3} %)", c.mass.volume, CAD_VOLUME, error * 100.0);
        let _ = std::fs::remove_dir_all(Path::new(&dir));
    }

    /// Inside the CAD solid of the fixture: the block, minus the hole around (20, 15) along z.
    fn in_block_hole(p: [f64; 3]) -> bool {
        let in_box = (0.0..=40.0).contains(&p[0]) && (0.0..=30.0).contains(&p[1]) && (0.0..=10.0).contains(&p[2]);
        in_box && (p[0] - 20.0).hypot(p[1] - 15.0) > 4.0
    }

    #[tokio::test]
    async fn gmsh_block_with_hole_gets_one_outward_face_surface_and_node_set_per_cad_face() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("faces");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let out = mesh(Arc::new(roots.clone()), Some(cfg), input(4.0)).await.unwrap();

        // 6 block faces and the hole wall: OpenCASCADE surfaces 1-7.
        let names = |kind: &str| -> Vec<String> {
            let mut v: Vec<String> = out
                .mesh
                .sets
                .iter()
                .filter(|s| s.kind == kind && s.name.contains("_F"))
                .map(|s| s.name.clone())
                .collect();
            v.sort();
            v
        };
        assert_eq!(names("surface"), (1..=7).map(|n| format!("S_F{}", n)).collect::<Vec<_>>());
        assert_eq!(names("node"), (1..=7).map(|n| format!("N_F{}", n)).collect::<Vec<_>>());

        let deck = "*INCLUDE, INPUT=block_hole.inp\n*MATERIAL, NAME=STEEL\n*ELASTIC\n210000, 0.3\n*SOLID SECTION, ELSET=Eall, MATERIAL=STEEL\n";
        std::fs::write(dir.join("deck.inp"), deck).unwrap();
        let c = check(&roots, MeshCheckIn { path: "deck.inp".into() }).unwrap();
        assert_eq!(c.verdict, "OK", "{:?} {:?}", c.problems.items, c.notes);

        // The surfaces cover every exterior face exactly once; each face's nodes are in the node set
        // of its CAD face, and its outward normal leaves the CAD solid.
        let m = cgx_core::read_inp_mesh(&dir.join("block_hole.inp")).unwrap();
        let mut covered = Vec::new();
        for n in 1..=7 {
            let nset: std::collections::HashSet<u32> = m.sets[&format!("N_F{}", n)].node_ids.iter().copied().collect();
            let faces = cgx_core::faces_of_surface(&m, &format!("S_F{}", n)).unwrap();
            assert_eq!(faces.len(), m.surfaces[&format!("S_F{}", n)].len(), "every S_F{} entry is a valid tet face", n);
            for f in &faces {
                assert!(
                    cgx_core::face_nodes(&m, f).iter().all(|id| nset.contains(id)),
                    "S_F{} face {:?} leaves N_F{}",
                    n,
                    f,
                    n
                );
                let step = |d: f64| [0, 1, 2].map(|k| f.centroid[k] + d * f.normal[k]);
                assert!(
                    !in_block_hole(step(1.0)) && in_block_hole(step(-1.0)),
                    "S_F{} face {:?} does not face out of the part",
                    n,
                    f
                );
                covered.push((f.element, f.face));
            }
        }
        covered.sort_unstable();
        let exterior: Vec<(u32, u8)> = cgx_core::exterior_faces(&m).iter().map(|f| (f.element, f.face)).collect();
        assert_eq!(covered, exterior);
        let _ = std::fs::remove_dir_all(Path::new(&dir));
    }

    fn close(got: &[f64], want: &[f64], tol: f64) -> bool {
        got.len() == want.len() && got.iter().zip(want).all(|(g, w)| (g - w).abs() <= tol)
    }

    /// The same line: parallel unit vectors, either sign.
    fn parallel(a: [f64; 3], b: [f64; 3]) -> bool {
        (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]).abs() > 1.0 - 1e-9
    }

    #[tokio::test]
    async fn gmsh_face_table_has_the_block_planes_and_the_hole_cylinder() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("table");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let out = mesh(Arc::new(roots), Some(cfg), input(4.0)).await.unwrap();

        let hole = 8.0 * std::f64::consts::PI * 10.0;
        let lid = 1200.0 - 16.0 * std::f64::consts::PI;
        // name, outward normal, area, centroid
        let planes = [
            ("F1", [-1.0, 0.0, 0.0], 300.0, [0.0, 15.0, 5.0]),
            ("F2", [0.0, -1.0, 0.0], 400.0, [20.0, 0.0, 5.0]),
            ("F3", [0.0, 0.0, 1.0], lid, [20.0, 15.0, 10.0]),
            ("F4", [0.0, 1.0, 0.0], 400.0, [20.0, 30.0, 5.0]),
            ("F5", [0.0, 0.0, -1.0], lid, [20.0, 15.0, 0.0]),
            ("F6", [1.0, 0.0, 0.0], 300.0, [40.0, 15.0, 5.0]),
        ];
        assert_eq!(
            out.faces.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["F1", "F2", "F3", "F4", "F5", "F6", "F7"]
        );
        for (row, (name, normal, area, centroid)) in out.faces.iter().zip(planes) {
            assert_eq!((row.name.as_str(), row.surface_type.as_str()), (name, "plane"), "{:?}", row);
            assert!(close(&row.normal.unwrap(), &normal, 1e-9), "{:?}", row);
            assert!((row.area - area).abs() < 1e-6 * area, "{:?}", row);
            assert!(close(&row.centroid, &centroid, 1e-6), "{:?}", row);
            assert!(row.axis.is_none() && row.radius.is_none(), "{:?}", row);
        }
        let f7 = &out.faces[6];
        assert_eq!(f7.surface_type, "cylinder", "{:?}", f7);
        assert!((f7.radius.unwrap() - 4.0).abs() < 1e-9, "{:?}", f7);
        let axis = f7.axis.as_ref().unwrap();
        assert!(parallel(axis.direction, [0.0, 0.0, 1.0]), "{:?}", f7);
        assert!(close(&axis.point, &[20.0, 15.0, 5.0], 1e-6), "{:?}", f7);
        assert!((f7.area - hole).abs() < 1e-6 * hole, "{:?}", f7);
        assert!(f7.normal.is_none(), "{:?}", f7);

        for row in &out.faces {
            let nset = out.mesh.sets.iter().find(|s| s.name == format!("N_{}", row.name)).unwrap();
            assert_eq!(row.nodes, nset.size, "{:?}", row);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_remeshing_at_another_size_keeps_every_face_name_on_the_same_geometry() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("remesh");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let roots = Arc::new(roots);
        let mut runs = Vec::new();
        for (size, output) in [(4.0, "coarse.inp"), (2.0, "fine.inp")] {
            let p = CadMeshIn {
                output_path: output.into(),
                ..input(size)
            };
            let out = mesh(roots.clone(), Some(cfg.clone()), p).await.unwrap();
            let m = cgx_core::read_inp_mesh(&dir.join(output)).unwrap();
            runs.push((out, m));
        }
        let [(coarse, coarse_mesh), (fine, fine_mesh)] = &runs[..] else {
            unreachable!()
        };
        assert!(fine.mesh.nodes > 3 * coarse.mesh.nodes, "{} vs {} nodes", fine.mesh.nodes, coarse.mesh.nodes);
        assert_eq!(coarse.faces.len(), 7);
        assert_eq!(
            coarse.faces.iter().map(|f| &f.name).collect::<Vec<_>>(),
            fine.faces.iter().map(|f| &f.name).collect::<Vec<_>>()
        );

        // The mesh faces of S_F<n>: their total area and area-weighted centroid (flat faces between corner nodes, so a curved
        // face meshes a little smaller: -2 % on the hole at size 4).
        let meshed = |m: &cgx_core::InpMesh, name: &str| {
            let faces = cgx_core::faces_of_surface(m, &format!("S_{}", name)).unwrap();
            let area: f64 = faces.iter().map(|f| f.area).sum();
            let centroid = [0, 1, 2].map(|k| faces.iter().map(|f| f.area * f.centroid[k]).sum::<f64>() / area);
            (area, centroid)
        };
        for (a, b) in coarse.faces.iter().zip(&fine.faces) {
            assert_eq!(a.surface_type, b.surface_type, "{:?} vs {:?}", a, b);
            assert!((a.area - b.area).abs() < 1e-6 * a.area, "{:?} vs {:?}", a, b);
            assert!(close(&a.centroid, &b.centroid, 1e-6), "{:?} vs {:?}", a, b);
            assert!(b.nodes > a.nodes, "{:?} vs {:?}", a, b);
            for (m, row) in [(coarse_mesh, a), (fine_mesh, b)] {
                let (area, centroid) = meshed(m, &row.name);
                assert!((area - row.area).abs() < 0.05 * row.area, "S_{} meshes {} mm^2 of {:?}", row.name, area, row);
                assert!(
                    close(&centroid, &row.centroid, 0.05),
                    "S_{} is centred at {:?}, not on {:?}",
                    row.name,
                    centroid,
                    row
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Largest distance (mm) of a C3D10 mid-side node from the midpoint of its edge's corners, over the elements of `file`.
    fn largest_mid_node_offset(file: &Path) -> f64 {
        let m = cgx_core::read_inp_mesh(file).unwrap();
        // CalculiX C3D10, 0-based: nodes 4-9 sit on edges 0-1, 1-2, 2-0, 0-3, 1-3, 2-3.
        let edges = [(4, 0, 1), (5, 1, 2), (6, 2, 0), (7, 0, 3), (8, 1, 3), (9, 2, 3)];
        let mut worst: f64 = 0.0;
        for e in &m.elements {
            let xyz = |k: usize| {
                let n = &m.nodes[m.node_index[&e.nodes[k]]];
                [n.x, n.y, n.z]
            };
            for (mid, a, b) in edges {
                let (p, q, r) = (xyz(a), xyz(b), xyz(mid));
                let d = (0..3).map(|k| (r[k] - (p[k] + q[k]) / 2.0).powi(2)).sum::<f64>().sqrt();
                worst = worst.max(d);
            }
        }
        worst
    }

    #[tokio::test]
    async fn gmsh_straight_sided_puts_every_mid_side_node_on_its_edge_midpoint() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("straight");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let roots = Arc::new(roots);
        let curved = mesh(roots.clone(), Some(cfg.clone()), input(4.0)).await.unwrap();
        let straight = CadMeshIn {
            output_path: "straight.inp".into(),
            straight_sided: true,
            ..input(4.0)
        };
        let straight = mesh(roots, Some(cfg), straight).await.unwrap();
        assert_eq!(straight.mesh.nodes, curved.mesh.nodes);

        // A 4 mm edge on the R4 hole wall bulges about 0.5 mm when its mid-side node sits on the cylinder.
        let bulge = largest_mid_node_offset(&dir.join("block_hole.inp"));
        assert!(bulge > 0.1, "curved by default: largest offset {} mm", bulge);
        let offset = largest_mid_node_offset(&dir.join("straight.inp"));
        assert!(offset < 1e-9, "straight-sided: largest offset {} mm", offset);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_negative_jacobian_warnings_get_a_hint_that_names_straight_sided() {
        let Some(real) = real_gmsh() else { return };
        let (dir, roots) = sandbox("jacobian");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let roots = Arc::new(roots);
        // Gmsh itself, then the warning it gives for the lens cap at size 2.
        let warning = "Warning : Volume mesh: worst distortion = -0.872443 (avg = 0.947708, 86 elements with jac. < 0)";
        let cfg = fake_gmsh(&dir, &format!("'{}' \"$@\" && echo '{}'", real.binary.display(), warning));

        let plain = mesh(roots.clone(), Some(real), input(4.0)).await.unwrap();
        assert!(plain.hint.is_none(), "no Jacobian warning, no hint: {:?}", plain.hint);

        let warned = CadMeshIn {
            output_path: "warned.inp".into(),
            ..input(4.0)
        };
        let out = mesh(roots, Some(cfg), warned).await.unwrap();
        assert!(out.gmsh_warnings.iter().any(|w| w.contains("jac. < 0")), "{:?}", out.gmsh_warnings);
        let hint = out.hint.expect("a hint");
        assert!(hint.contains("straight_sided=true"), "{}", hint);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_existing_output_is_refused_unless_overwrite_is_set() {
        let (dir, roots) = sandbox("exists");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        std::fs::write(dir.join("block_hole.inp"), "** keep me\n").unwrap();
        let cfg = fake_gmsh(&dir, "exit 1");
        let e = mesh(Arc::new(roots), Some(cfg), input(4.0)).await.unwrap_err();
        assert_eq!(e.code, "RESULTS_EXIST", "{}", e.message);
        assert!(e.message.contains("block_hole.inp"), "{}", e.message);
        assert!(e.hint.unwrap().contains("overwrite=true"));
        assert_eq!(std::fs::read_to_string(dir.join("block_hole.inp")).unwrap(), "** keep me\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_overwrite_true_replaces_an_existing_output() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("overwrite");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        std::fs::write(dir.join("block_hole.inp"), "** old\n").unwrap();
        let out = mesh(Arc::new(roots), Some(cfg), CadMeshIn { overwrite: true, ..input(4.0) }).await.unwrap();
        assert!(out.mesh.elements > 100);
        assert!(!std::fs::read_to_string(dir.join("block_hole.inp")).unwrap().contains("** old"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_more_than_one_solid_is_refused_with_the_solid_count() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("solids");
        std::fs::copy(TWO_SOLIDS, dir.join("two_blocks.step")).unwrap();
        let p = CadMeshIn {
            step_path: "two_blocks.step".into(),
            output_path: "two_blocks.inp".into(),
            ..input(4.0)
        };
        let e = mesh(Arc::new(roots), Some(cfg), p).await.unwrap_err();
        assert_eq!(e.code, "GMSH_FAILED", "{}", e.message);
        assert!(e.message.contains("2 solids"), "{}", e.message);
        assert!(!dir.join("two_blocks.inp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_an_unreadable_step_file_returns_gmsh_message() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("unreadable");
        std::fs::write(dir.join("block_hole.step"), "this is not a STEP file\n").unwrap();
        let e = mesh(Arc::new(roots), Some(cfg), input(4.0)).await.unwrap_err();
        assert_eq!(e.code, "GMSH_FAILED", "{}", e.message);
        assert!(e.message.contains("Could not read file"), "Gmsh's own message: {}", e.message);
        assert!(e.hint.unwrap().contains("gmsh"), "the hint points at the run directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_or_non_step_input_is_refused_before_gmsh_runs() {
        let (dir, roots) = sandbox("missing");
        let roots = Arc::new(roots);
        let cfg = fake_gmsh(&dir, "touch ran; exit 1");
        let e = mesh(roots.clone(), Some(cfg.clone()), input(4.0)).await.unwrap_err();
        assert_eq!(e.code, "FILE_NOT_FOUND", "{}", e.message);
        std::fs::write(dir.join("part.iges"), "").unwrap();
        let e = mesh(
            roots,
            Some(cfg),
            CadMeshIn {
                step_path: "part.iges".into(),
                ..input(4.0)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, "BAD_EXTENSION", "{}", e.message);
        assert!(!dir.join(".calculix-mcp").exists(), "no Gmsh run was staged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn paths_outside_the_models_folder_are_refused() {
        let (dir, roots) = sandbox("outside");
        let (other, _) = sandbox("outside-other");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        std::fs::copy(FIXTURE, other.join("block_hole.step")).unwrap();
        let roots = Arc::new(roots);
        let cfg = fake_gmsh(&dir, "exit 1");
        let outside_step = other.join("block_hole.step").display().to_string();
        let outside_out = other.join("out.inp").display().to_string();
        let relative_step = format!("../{}/block_hole.step", other.file_name().unwrap().to_string_lossy());
        for p in [
            CadMeshIn {
                step_path: outside_step,
                ..input(4.0)
            },
            CadMeshIn {
                step_path: relative_step,
                ..input(4.0)
            },
            CadMeshIn {
                output_path: outside_out,
                ..input(4.0)
            },
            CadMeshIn {
                output_path: "../out.inp".into(),
                ..input(4.0)
            },
        ] {
            let what = format!("{} -> {}", p.step_path, p.output_path);
            let e = mesh(roots.clone(), Some(cfg.clone()), p).await.unwrap_err();
            assert_eq!(e.code, "PATH_OUTSIDE_ROOTS", "{}: {}", what, e.message);
        }
        assert!(!other.join("out.inp").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[tokio::test]
    async fn a_hanging_gmsh_is_stopped_at_the_timeout() {
        let (dir, roots) = sandbox("hang");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let cfg = fake_gmsh(&dir, "echo 'Info    : meshing forever'; exec sleep 60");
        let started = Instant::now();
        let e = mesh(
            Arc::new(roots),
            Some(cfg),
            CadMeshIn {
                timeout_s: Some(1),
                ..input(4.0)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, "GMSH_FAILED", "{}", e.message);
        assert!(e.message.contains("did not finish within 1 s"), "{}", e.message);
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
        assert!(!dir.join("block_hole.inp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_crashing_gmsh_is_reported_with_its_error_lines() {
        let (dir, roots) = sandbox("crash");
        std::fs::copy(FIXTURE, dir.join("block_hole.step")).unwrap();
        let cfg = fake_gmsh(&dir, "echo 'Error   : out of memory'; kill -SEGV $$");
        let e = mesh(Arc::new(roots), Some(cfg), input(4.0)).await.unwrap_err();
        assert_eq!(e.code, "GMSH_FAILED", "{}", e.message);
        assert!(e.message.contains("signal 11"), "{}", e.message);
        assert!(e.message.contains("out of memory"), "{}", e.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn timeout_s_out_of_range_is_invalid() {
        let (dir, roots) = sandbox("timeout-range");
        let roots = Arc::new(roots);
        let cfg = fake_gmsh(&dir, "exit 1");
        for t in [0, 3601] {
            let e = mesh(
                roots.clone(),
                Some(cfg.clone()),
                CadMeshIn {
                    timeout_s: Some(t),
                    ..input(4.0)
                },
            )
            .await
            .unwrap_err();
            assert_eq!(e.code, "INVALID_ARGUMENT", "{}", e.message);
            assert!(e.message.contains("timeout_s"), "{}", e.message);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The one run directory staged in `dir`.
    fn staged_run_dir(dir: &Path) -> PathBuf {
        let runs: Vec<PathBuf> = std::fs::read_dir(dir.join(".calculix-mcp/gmsh")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(runs.len(), 1, "{:?}", runs);
        runs[0].clone()
    }

    #[tokio::test]
    async fn without_cut_planes_the_gmsh_script_is_unchanged() {
        let (dir, roots) = block_hole_sandbox("uncut-script");
        let cfg = fake_gmsh(&dir, "exit 1");
        let _ = mesh(roots, Some(cfg), input(4.0)).await.unwrap_err();
        let script = std::fs::read_to_string(staged_run_dir(&dir).join(GEO_NAME)).unwrap();
        assert_eq!(
            script,
            include_str!("../tests/fixtures/uncut_size4.geo"),
            "the script cad_mesh wrote before cut_planes existed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mesh volume of a cad_mesh output, from mesh_check on a deck around it.
    fn checked_volume(roots: &Roots, dir: &Path, include: &str) -> f64 {
        let deck = format!(
            "*INCLUDE, INPUT={}\n*MATERIAL, NAME=STEEL\n*ELASTIC\n210000, 0.3\n*SOLID SECTION, ELSET=Eall, MATERIAL=STEEL\n",
            include
        );
        std::fs::write(dir.join("deck.inp"), deck).unwrap();
        let c = check(roots, MeshCheckIn { path: "deck.inp".into() }).unwrap();
        assert_eq!(c.verdict, "OK", "{}: {:?} {:?}", include, c.problems.items, c.notes);
        assert_eq!(
            (c.free_nodes.count, c.quality.non_positive_volume.count, c.parts.count),
            (0, 0, 1),
            "{}",
            include
        );
        c.mass.volume
    }

    fn plane(point: [f64; 3], normal: [f64; 3]) -> CutPlane {
        CutPlane { point, normal }
    }

    #[tokio::test]
    async fn gmsh_one_cut_plane_keeps_the_half_behind_its_normal_and_lists_the_cut_face() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = block_hole_sandbox("half");
        let full = mesh(roots.clone(), Some(cfg.clone()), input(4.0)).await.unwrap();
        let full_volume = checked_volume(&roots, &dir, "block_hole.inp");
        assert!(full.faces.iter().all(|f| !f.cut), "{:?}", full.faces);

        // Mid-thickness, normal up: the bottom half (z <= 5) stays.
        let half = CadMeshIn {
            output_path: "half.inp".into(),
            cut_planes: vec![plane([20.0, 15.0, 5.0], [0.0, 0.0, 2.0])],
            ..input(4.0)
        };
        let out = mesh(roots.clone(), Some(cfg), half).await.unwrap();
        let volume = checked_volume(&roots, &dir, "half.inp");
        assert!((volume / full_volume - 0.5).abs() < 0.005, "half {} of full {}", volume, full_volume);
        let bb = out.mesh.bounding_box.as_ref().unwrap();
        assert!(close(&bb.min, &[0.0, 0.0, 0.0], 1e-9) && close(&bb.max, &[40.0, 30.0, 5.0], 1e-9), "{:?}", bb);

        let cut: Vec<&FaceRow> = out.faces.iter().filter(|f| f.cut).collect();
        assert_eq!(cut.len(), 1, "{:?}", out.faces);
        let lid = 1200.0 - 16.0 * std::f64::consts::PI;
        let f = cut[0];
        assert_eq!(f.surface_type, "plane", "{:?}", f);
        assert!(
            close(&f.normal.unwrap(), &[0.0, 0.0, 1.0], 1e-9),
            "the normal points out of the kept part: {:?}",
            f
        );
        assert!((f.area - lid).abs() < 1e-6 * lid, "{:?}", f);
        assert!(close(&f.centroid, &[20.0, 15.0, 5.0], 1e-6), "{:?}", f);
        let sets: Vec<&str> = out.mesh.sets.iter().map(|s| s.name.as_str()).collect();
        for set in [format!("N_{}", f.name), format!("S_{}", f.name)] {
            assert!(sets.contains(&set.as_str()), "{} in {:?}", set, sets);
        }
        assert_eq!(out.faces.len(), 7, "bottom, cut face, four half sides, half hole: {:?}", out.faces);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_an_oblique_cut_plane_through_the_centre_halves_the_part() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = block_hole_sandbox("oblique");
        // The block with its hole is point-symmetric about its centre, so any plane through the centre halves it.
        let normal = [1.0, 1.0, 1.0];
        let p = CadMeshIn {
            cut_planes: vec![plane([20.0, 15.0, 5.0], normal)],
            ..input(4.0)
        };
        let out = mesh(roots.clone(), Some(cfg), p).await.unwrap();
        let volume = checked_volume(&roots, &dir, "block_hole.inp");
        assert!((volume / CAD_VOLUME - 0.5).abs() < 0.005, "half {} of CAD {}", volume, CAD_VOLUME);
        let unit = normal.map(|x| x / 3f64.sqrt());
        let cut: Vec<&FaceRow> = out.faces.iter().filter(|f| f.cut).collect();
        assert!(!cut.is_empty(), "{:?}", out.faces);
        for f in cut {
            assert!(close(&f.normal.unwrap(), &unit, 1e-6), "{:?}", f);
            let offset: f64 = (0..3).map(|k| (f.centroid[k] - [20.0, 15.0, 5.0][k]) * unit[k]).sum();
            assert!(offset.abs() < 1e-6, "on the plane: {:?}", f);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_two_cut_planes_keep_a_quarter_with_sets_for_every_cut_face() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = block_hole_sandbox("quarter");
        // x <= 20 through the hole axis and z <= 5: the x cut meets the hole, so it leaves two 11 x 5 mm faces.
        let p = CadMeshIn {
            cut_planes: vec![plane([20.0, 0.0, 0.0], [1.0, 0.0, 0.0]), plane([0.0, 0.0, 5.0], [0.0, 0.0, 1.0])],
            ..input(4.0)
        };
        let out = mesh(roots.clone(), Some(cfg), p).await.unwrap();
        let volume = checked_volume(&roots, &dir, "block_hole.inp");
        assert!((volume / CAD_VOLUME - 0.25).abs() < 0.005, "quarter {} of CAD {}", volume, CAD_VOLUME);

        let cut: Vec<&FaceRow> = out.faces.iter().filter(|f| f.cut).collect();
        let along = |normal: [f64; 3]| -> Vec<&FaceRow> { cut.iter().copied().filter(|f| close(&f.normal.unwrap(), &normal, 1e-9)).collect() };
        let (z_cut, x_cut) = (along([0.0, 0.0, 1.0]), along([1.0, 0.0, 0.0]));
        assert_eq!((cut.len(), z_cut.len(), x_cut.len()), (3, 1, 2), "{:?}", out.faces);
        let half_lid = 600.0 - 8.0 * std::f64::consts::PI;
        assert!((z_cut[0].area - half_lid).abs() < 1e-6 * half_lid, "{:?}", z_cut);
        assert!(x_cut.iter().all(|f| (f.area - 55.0).abs() < 1e-6 * 55.0), "{:?}", x_cut);

        let m = cgx_core::read_inp_mesh(&dir.join("block_hole.inp")).unwrap();
        let names: std::collections::HashSet<&str> = cut.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names.len(), 3, "one row per cut face: {:?}", cut);
        for f in &cut {
            assert!(!m.sets[&format!("N_{}", f.name)].node_ids.is_empty(), "N_{}", f.name);
            let faces = cgx_core::faces_of_surface(&m, &format!("S_{}", f.name)).unwrap();
            assert!(!faces.is_empty(), "S_{}", f.name);
            let normal = f.normal.unwrap();
            assert!(
                faces.iter().all(|t| close(&t.normal, &normal, 1e-9)),
                "S_{} faces out along {:?}",
                f.name,
                normal
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_zero_or_non_finite_cut_plane_is_refused_before_gmsh_runs() {
        let (dir, roots) = block_hole_sandbox("bad-plane");
        let cfg = fake_gmsh(&dir, "touch ran; exit 1");
        for (bad, field) in [
            (plane([0.0; 3], [0.0; 3]), "cut_planes[1].normal"),
            (plane([0.0; 3], [f64::NAN, 0.0, 1.0]), "cut_planes[1].normal"),
            (plane([f64::INFINITY, 0.0, 0.0], [1.0, 0.0, 0.0]), "cut_planes[1].point"),
        ] {
            let p = CadMeshIn {
                cut_planes: vec![plane([20.0, 15.0, 5.0], [0.0, 0.0, 1.0]), bad],
                ..input(4.0)
            };
            let e = mesh(roots.clone(), Some(cfg.clone()), p).await.unwrap_err();
            assert_eq!(e.code, "INVALID_ARGUMENT", "{}", e.message);
            assert!(e.message.contains(field), "{} names {}", e.message, field);
        }
        assert!(!dir.join(".calculix-mcp").exists(), "no Gmsh run was staged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_a_cut_plane_that_misses_or_removes_the_part_is_invalid() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = block_hole_sandbox("miss");
        let mid = plane([20.0, 15.0, 5.0], [0.0, 0.0, 1.0]);
        // Above the block with the normal up keeps all of it; with the normal down, it keeps nothing.
        for (miss, words) in [
            (plane([0.0, 0.0, 50.0], [0.0, 0.0, 1.0]), "refused cut_planes[1]: it misses the part"),
            (plane([0.0, 0.0, 50.0], [0.0, 0.0, -1.0]), "refused cut_planes[1]: it removes all of the part"),
            (plane([0.0, 0.0, 7.0], [0.0, 0.0, -1.0]), "refused cut_planes[1]: it removes all of the part"),
        ] {
            let p = CadMeshIn {
                cut_planes: vec![mid.clone(), miss],
                ..input(4.0)
            };
            let e = mesh(roots.clone(), Some(cfg.clone()), p).await.unwrap_err();
            assert_eq!(e.code, "INVALID_ARGUMENT", "{}", e.message);
            assert!(e.message.contains(words), "{}", e.message);
            assert!(e.hint.unwrap().contains("normal points away from"));
        }
        assert!(!dir.join("block_hole.inp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gmsh_an_original_face_in_the_cut_plane_is_not_marked_cut() {
        let Some(cfg) = real_gmsh() else { return };
        let (dir, roots) = sandbox("stepped");
        std::fs::copy(STEPPED, dir.join("stepped_block.step")).unwrap();
        let roots = Arc::new(roots);
        // z <= 5 keeps the low step whole and cuts the tall one: both tops then lie in z = 5 facing up.
        let p = CadMeshIn {
            step_path: "stepped_block.step".into(),
            output_path: "stepped_block.inp".into(),
            cut_planes: vec![plane([0.0, 0.0, 5.0], [0.0, 0.0, 1.0])],
            ..input(2.0)
        };
        let out = mesh(roots.clone(), Some(cfg), p).await.unwrap();
        let volume = checked_volume(&roots, &dir, "stepped_block.inp");
        assert!((volume - 2000.0).abs() < 1e-6 * 2000.0, "40 x 10 x 5 mm kept: {}", volume);

        let up: Vec<&FaceRow> = out
            .faces
            .iter()
            .filter(|f| f.normal.is_some_and(|n| close(&n, &[0.0, 0.0, 1.0], 1e-9)))
            .collect();
        assert_eq!(up.len(), 2, "{:?}", out.faces);
        let (original, cut): (Vec<&FaceRow>, Vec<&FaceRow>) = up.iter().partition(|f| f.centroid[0] < 20.0);
        assert!(close(&original[0].centroid, &[10.0, 5.0, 5.0], 1e-6) && !original[0].cut, "{:?}", original);
        assert!(close(&cut[0].centroid, &[30.0, 5.0, 5.0], 1e-6) && cut[0].cut, "{:?}", cut);
        assert_eq!(out.faces.iter().filter(|f| f.cut).count(), 1, "{:?}", out.faces);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
