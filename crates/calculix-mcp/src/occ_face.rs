// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! The surface of one CAD face, read from the OpenCASCADE BREP file Gmsh saves for that face alone.
//!
//! The file holds a single face, so its `Surfaces` table has one entry. Its geometry is in the
//! face's local frame; the face's location (last line) and the surface's location (`Fa` record)
//! map it to the model.

/// The kind of surface a CAD face lies on, as OpenCASCADE stores it.
#[derive(Debug, Clone, PartialEq)]
pub enum Surface {
    Plane,
    Cylinder { origin: [f64; 3], axis: [f64; 3], radius: f64 },
    Cone,
    Sphere,
    Torus,
    Other,
}

impl Surface {
    pub fn kind(&self) -> &'static str {
        match self {
            Surface::Plane => "plane",
            Surface::Cylinder { .. } => "cylinder",
            Surface::Cone => "cone",
            Surface::Sphere => "sphere",
            Surface::Torus => "torus",
            Surface::Other => "other",
        }
    }
}

/// An affine map as three rows of `[a b c t]` (gp_Trsf as BREP writes it).
type Trsf = [[f64; 4]; 3];

const IDENTITY: Trsf = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];

fn compose(a: &Trsf, b: &Trsf) -> Trsf {
    let mut c = [[0.0; 4]; 3];
    for i in 0..3 {
        for j in 0..4 {
            c[i][j] = (0..3).map(|k| a[i][k] * b[k][j]).sum::<f64>() + if j == 3 { a[i][3] } else { 0.0 };
        }
    }
    c
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn inverse(t: &Trsf) -> Result<Trsf, String> {
    // The inverse of the 3x3 part with rows r0, r1, r2 has columns r1 x r2, r2 x r0, r0 x r1, over the determinant.
    let row = |i: usize| [t[i][0], t[i][1], t[i][2]];
    let cols = [cross(row(1), row(2)), cross(row(2), row(0)), cross(row(0), row(1))];
    let det: f64 = (0..3).map(|k| row(0)[k] * cols[0][k]).sum();
    if det.abs() < 1e-300 {
        return Err("a BREP location is singular".into());
    }
    Ok([0, 1, 2].map(|i| {
        let r = cols.map(|c| c[i] / det);
        [r[0], r[1], r[2], -(r[0] * t[0][3] + r[1] * t[1][3] + r[2] * t[2][3])]
    }))
}

fn power(t: &Trsf, p: i64) -> Result<Trsf, String> {
    let base = if p < 0 { inverse(t)? } else { *t };
    Ok((0..p.unsigned_abs()).fold(IDENTITY, |acc, _| compose(&acc, &base)))
}

fn apply_point(t: &Trsf, p: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| t[i][0] * p[0] + t[i][1] * p[1] + t[i][2] * p[2] + t[i][3])
}

fn apply_vector(t: &Trsf, v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| t[i][0] * v[0] + t[i][1] * v[1] + t[i][2] * v[2])
}

fn norm(v: [f64; 3]) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

struct Tokens<'a>(std::str::SplitWhitespace<'a>);

impl Tokens<'_> {
    fn next<T: std::str::FromStr>(&mut self, what: &str) -> Result<T, String> {
        let t = self.0.next().ok_or_else(|| format!("the BREP file ends inside {}", what))?;
        t.parse().map_err(|_| format!("the BREP file has '{}' in {}", t, what))
    }

    fn point(&mut self, what: &str) -> Result<[f64; 3], String> {
        Ok([self.next(what)?, self.next(what)?, self.next(what)?])
    }
}

/// The text after the line that starts with `header`.
fn section<'a>(text: &'a str, header: &str) -> Result<Tokens<'a>, String> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(header) {
            return Ok(Tokens(text[offset..].split_whitespace()));
        }
        offset += line.len();
    }
    Err(format!("the BREP file has no {} section", header))
}

/// The location table: entry i (1-based) is element i - 1.
fn locations(text: &str) -> Result<Vec<Trsf>, String> {
    let mut t = section(text, "Locations")?;
    t.next::<String>("Locations")?;
    let n: usize = t.next("Locations")?;
    let mut table: Vec<Trsf> = Vec::with_capacity(n);
    for _ in 0..n {
        match t.next::<u8>("Locations")? {
            1 => {
                let mut m = [[0.0; 4]; 3];
                for row in &mut m {
                    for v in row.iter_mut() {
                        *v = t.next("Locations")?;
                    }
                }
                table.push(m);
            }
            2 => {
                // As OpenCASCADE reads it: L = L1^p1, then L = Lk^pk * L for each further pair.
                let mut l = IDENTITY;
                loop {
                    let i: usize = t.next("Locations")?;
                    if i == 0 {
                        break;
                    }
                    let p: i64 = t.next("Locations")?;
                    let base = table.get(i - 1).ok_or_else(|| format!("BREP location {} is not defined", i))?;
                    l = compose(&power(base, p)?, &l);
                }
                table.push(l);
            }
            k => return Err(format!("unknown BREP location type {}", k)),
        }
    }
    Ok(table)
}

fn location(table: &[Trsf], index: usize) -> Result<Trsf, String> {
    match index {
        0 => Ok(IDENTITY),
        i => table.get(i - 1).copied().ok_or_else(|| format!("BREP location {} is not defined", i)),
    }
}

/// One entry of the `Surfaces` table, in the surface's own frame. Trimmed surfaces are their basis.
fn surface(t: &mut Tokens) -> Result<Surface, String> {
    let what = "Surfaces";
    let code: u8 = t.next(what)?;
    let mut frame = || -> Result<([f64; 3], [f64; 3]), String> {
        let (origin, axis) = (t.point(what)?, t.point(what)?);
        t.point(what)?;
        t.point(what)?;
        Ok((origin, axis))
    };
    Ok(match code {
        1 => Surface::Plane,
        2 => {
            let (origin, axis) = frame()?;
            Surface::Cylinder {
                origin,
                axis,
                radius: t.next(what)?,
            }
        }
        3 => Surface::Cone,
        4 => Surface::Sphere,
        5 => Surface::Torus,
        10 => {
            for _ in 0..4 {
                t.next::<f64>(what)?;
            }
            surface(t)?
        }
        _ => Surface::Other,
    })
}

/// The surface of the single face in a BREP file, mapped to model coordinates.
pub fn read(text: &str) -> Result<Surface, String> {
    let table = locations(text)?;
    let mut s = section(text, "Surfaces")?;
    s.next::<String>("Surfaces")?;
    match s.next::<usize>("Surfaces")? {
        1 => {}
        n => return Err(format!("the BREP file has {} surfaces; one face was expected", n)),
    }
    let surf = surface(&mut s)?;

    let mut fa = section(text, "Fa")?;
    fa.next::<String>("Fa")?;
    let (_natural, _tol, _index): (u8, f64, usize) = (fa.next("Fa")?, fa.next("Fa")?, fa.next("Fa")?);
    let surface_location = location(&table, fa.next("Fa")?)?;
    let root = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let mut r = Tokens(root.split_whitespace());
    r.next::<String>("the shape line")?;
    let shape_location = location(&table, r.next("the shape line")?)?;
    let to_model = compose(&shape_location, &surface_location);

    Ok(match surf {
        Surface::Cylinder { origin, axis, radius } => {
            let a = apply_vector(&to_model, axis);
            Surface::Cylinder {
                origin: apply_point(&to_model, origin),
                axis: a.map(|x| x / norm(a)),
                radius: radius * norm(apply_vector(&to_model, [1.0, 0.0, 0.0])),
            }
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hole wall of the block fixture as Gmsh saves it: an R4 cylinder along z through (20, 15).
    const HOLE: &str = "CASCADE Topology V1, (c) Matra-Datavision
Locations 0
Curve2ds 0
Curves 0
Polygon3D 0
PolygonOnTriangulations 0
Surfaces 1
2 20 15 -1 0 0 1 1 0 -0 -0 1 0 4
Triangulations 0

TShapes 1
Fa
0  1e-07 1 0

0111000
*

+1 0
";

    fn with_locations(locations: &str, surface_location: usize, shape_location: usize) -> String {
        HOLE.replace("Locations 0\n", locations)
            .replace("0  1e-07 1 0", &format!("0  1e-07 1 {}", surface_location))
            .replace("\n+1 0", &format!("\n+1 {}", shape_location))
    }

    fn close(a: [f64; 3], b: [f64; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-12)
    }

    #[test]
    fn a_cylinder_without_locations_keeps_its_frame() {
        let Surface::Cylinder { origin, axis, radius } = read(HOLE).unwrap() else {
            panic!()
        };
        assert!(close(origin, [20.0, 15.0, -1.0]) && close(axis, [0.0, 0.0, 1.0]) && radius == 4.0);
    }

    #[test]
    fn the_face_and_surface_locations_move_the_axis_into_the_model() {
        // 1: turn 90 degrees about x (z -> -y), 2: shift by (100, 0, 0), 3: the composite 2 * 1.
        let locations = "Locations 3
1
              1 0 0 0
              0 0 -1 0
              0 1 0 0
1
              1 0 0 100
              0 1 0 0
              0 0 1 0
2  1 1 2 1 0
";
        let turned_then_shifted = |s: &str| {
            let Surface::Cylinder { origin, axis, radius } = read(s).unwrap() else {
                panic!()
            };
            assert!(close(origin, [120.0, 1.0, 15.0]), "{:?}", origin);
            assert!(close(axis, [0.0, -1.0, 0.0]), "{:?}", axis);
            assert_eq!(radius, 4.0);
        };
        turned_then_shifted(&with_locations(locations, 1, 2));
        turned_then_shifted(&with_locations(locations, 3, 0));
        turned_then_shifted(&with_locations(locations, 0, 3));
    }

    #[test]
    fn the_inverse_power_of_a_location_undoes_it() {
        // 1: turn 90 degrees about x and shift by (100, 0, 0), so (x, y, z) -> (x + 100, -z, y); 2: its inverse.
        let locations = "Locations 2
1
              1 0 0 100
              0 0 -1 0
              0 1 0 0
2  1 -1 0
";
        let Surface::Cylinder { origin, axis, .. } = read(&with_locations(locations, 2, 0)).unwrap() else {
            panic!()
        };
        assert!(close(origin, [-80.0, -1.0, -15.0]), "{:?}", origin);
        assert!(close(axis, [0.0, 1.0, 0.0]), "{:?}", axis);
    }

    #[test]
    fn surface_codes_name_the_kind_and_a_trimmed_surface_is_its_basis() {
        for (line, kind) in [
            ("1 0 0 0 0 0 1 1 0 0 0 1 0", "plane"),
            ("3 0 0 0 0 0 1 1 0 0 0 1 0 5 0.5", "cone"),
            ("4 0 0 0 0 0 1 1 0 0 0 1 0 5", "sphere"),
            ("5 0 0 0 0 0 1 1 0 0 0 1 0 5 1", "torus"),
            ("10 0 1 0 1\n1 0 0 0 0 0 1 1 0 0 0 1 0", "plane"),
            ("9 0 0 0 0 1 1 2 2 2 2", "other"),
        ] {
            let text = HOLE.replace("2 20 15 -1 0 0 1 1 0 -0 -0 1 0 4", line);
            assert_eq!(read(&text).unwrap().kind(), kind, "{}", line);
        }
    }
}
