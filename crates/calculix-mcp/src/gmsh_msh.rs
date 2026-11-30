// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! Gmsh `.msh` (format 4.1, ASCII) to a CalculiX include file: a pure conversion, no Gmsh needed.

use std::collections::HashMap;

/// Gmsh element type of the 10-node (second-order) tetrahedron.
const GMSH_TET10: u32 = 11;
/// Gmsh element type of the 6-node (second-order) triangle.
const GMSH_TRI6: u32 = 9;
/// Gmsh element types of other volume elements, which this conversion does not write.
const GMSH_OTHER_VOLUMES: [(u32, &str); 4] = [(4, "4-node tetrahedra"), (5, "hexahedra"), (6, "prisms"), (7, "pyramids")];
/// CalculiX C3D10 node k is Gmsh tet10 node `GMSH_TO_CCX_TET10[k]`. Both put the corners first and
/// the mid-side nodes of edges 0-1, 1-2, 2-0, 0-3 next; the last two differ: CalculiX has edges 1-3
/// then 2-3 (0-based), Gmsh has 3-2 then 3-1.
const GMSH_TO_CCX_TET10: [usize; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 9, 8];
/// Corners (0-based) of the CalculiX tetrahedron faces S1-S4: 1-2-3, 1-2-4, 2-3-4, 1-3-4 (1-based).
/// Gmsh and CalculiX share the corner order, so these index the Gmsh tet10 too.
const TET_FACE_CORNERS: [[usize; 3]; 4] = [[0, 1, 2], [0, 1, 3], [1, 2, 3], [0, 2, 3]];
/// The widest number ccx reads in a data line.
const CCX_NUMBER_WIDTH: usize = 20;

/// The elements of one entity block of `$Elements`: all of one type on one CAD entity.
#[derive(Debug)]
pub struct ElementBlock {
    /// 0 point, 1 curve, 2 surface, 3 volume
    pub dim: u8,
    /// Tag of the CAD entity the elements lie on (for surfaces: the OpenCASCADE surface number)
    pub entity: i32,
    /// Gmsh element type number (9: 6-node triangle, 11: 10-node tetrahedron)
    pub element_type: u32,
    /// (element tag, node tags in Gmsh order)
    pub elements: Vec<(u64, Vec<u64>)>,
}

/// A parsed `.msh` file: node coordinates by tag, and the element blocks in file order.
#[derive(Debug, Default)]
pub struct Msh {
    pub nodes: HashMap<u64, [f64; 3]>,
    pub blocks: Vec<ElementBlock>,
}

/// The numbers of one `$Section ... $EndSection`, read in order.
struct Tokens<'a> {
    section: &'static str,
    it: Box<dyn Iterator<Item = &'a str> + 'a>,
}

impl<'a> Tokens<'a> {
    fn of(text: &'a str, section: &'static str) -> Result<Self, String> {
        let (open, close) = (format!("${}", section), format!("$End{}", section));
        let mut it = text.split_whitespace();
        it.by_ref()
            .find(|t| *t == open)
            .ok_or_else(|| format!("the .msh file has no {} section", open))?;
        Ok(Self {
            section,
            it: Box::new(it.take_while(move |t| *t != close)),
        })
    }

    fn next<T: std::str::FromStr>(&mut self) -> Result<T, String> {
        let t = self.it.next().ok_or_else(|| format!("the ${} section ends early", self.section))?;
        t.parse()
            .map_err(|_| format!("the ${} section has '{}' where a number was expected", self.section, t))
    }
}

/// Parse a Gmsh `.msh` file of format 4.1, ASCII.
pub fn parse(text: &str) -> Result<Msh, String> {
    let mut fmt = Tokens::of(text, "MeshFormat")?;
    let (version, file_type): (String, u8) = (fmt.next()?, fmt.next()?);
    if version != "4.1" {
        return Err(format!("the .msh file is format {}; only 4.1 is read", version));
    }
    if file_type != 0 {
        return Err("the .msh file is binary; only ASCII is read".into());
    }

    let mut t = Tokens::of(text, "Nodes")?;
    let (blocks, total): (usize, usize) = (t.next()?, t.next()?);
    let (_min, _max): (u64, u64) = (t.next()?, t.next()?);
    let mut nodes = HashMap::with_capacity(total);
    for _ in 0..blocks {
        let (dim, _entity, parametric, n): (u8, i32, u8, usize) = (t.next()?, t.next()?, t.next()?, t.next()?);
        let tags = (0..n).map(|_| t.next()).collect::<Result<Vec<u64>, _>>()?;
        // Parametric coordinates follow x y z on curves and surfaces when `parametric` is 1.
        let extra = if parametric == 1 { dim as usize } else { 0 };
        for tag in tags {
            let xyz = [t.next()?, t.next()?, t.next()?];
            for _ in 0..extra {
                t.next::<f64>()?;
            }
            nodes.insert(tag, xyz);
        }
    }

    let mut t = Tokens::of(text, "Elements")?;
    let (count, _total, _min, _max): (usize, usize, u64, u64) = (t.next()?, t.next()?, t.next()?, t.next()?);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let (dim, entity, element_type, n): (u8, i32, u32, usize) = (t.next()?, t.next()?, t.next()?, t.next()?);
        let per = nodes_per_element(element_type).ok_or_else(|| format!("unknown Gmsh element type {}", element_type))?;
        let mut elements = Vec::with_capacity(n);
        for _ in 0..n {
            let tag = t.next()?;
            elements.push((tag, (0..per).map(|_| t.next()).collect::<Result<Vec<u64>, _>>()?));
        }
        out.push(ElementBlock {
            dim,
            entity,
            element_type,
            elements,
        });
    }
    Ok(Msh { nodes, blocks: out })
}

/// Nodes of the Gmsh element types a first- or second-order mesh contains.
fn nodes_per_element(element_type: u32) -> Option<usize> {
    Some(match element_type {
        15 => 1,
        1 => 2,
        2 | 8 => 3,
        3 | 4 => 4,
        7 => 5,
        6 | GMSH_TRI6 => 6,
        5 | 16 => 8,
        10 => 9,
        GMSH_TET10 => 10,
        _ => return None,
    })
}

/// The CalculiX include file: `*NODE` (NSET=Nall) with the nodes the tetrahedra use, then the
/// 10-node tetrahedra as `*ELEMENT, TYPE=C3D10, ELSET=Eall`, numbered from 1 in file order.
/// For each CAD surface n with boundary triangles, `*NSET, NSET=N_F<n>` lists the nodes of its
/// triangles and `*SURFACE, NAME=S_F<n>, TYPE=ELEMENT` the tetrahedron faces (S1-S4) they cover.
/// `header` becomes a `**` comment line at the top.
pub fn to_include(msh: &Msh, header: &str) -> Result<String, String> {
    if let Some((_, what)) = GMSH_OTHER_VOLUMES
        .iter()
        .find(|(ty, _)| msh.blocks.iter().any(|b| b.dim == 3 && b.element_type == *ty))
    {
        return Err(format!("the mesh contains {}; only 10-node tetrahedra are converted", what));
    }
    let tets: Vec<&Vec<u64>> = msh
        .blocks
        .iter()
        .filter(|b| b.element_type == GMSH_TET10)
        .flat_map(|b| b.elements.iter().map(|(_, n)| n))
        .collect();
    if tets.is_empty() {
        return Err("the mesh contains no 10-node tetrahedra".into());
    }
    let mut used: Vec<u64> = tets.iter().flat_map(|n| n.iter().copied()).collect();
    used.sort_unstable();
    used.dedup();

    let mut text = String::new();
    for line in header.lines() {
        text += &format!("** {}\n", line);
    }
    text += "*NODE, NSET=Nall\n";
    for tag in &used {
        let p = msh.nodes.get(tag).ok_or_else(|| format!("element node {} has no coordinates in $Nodes", tag))?;
        text += &format!("{}, {}, {}, {}\n", tag, ccx_number(p[0]), ccx_number(p[1]), ccx_number(p[2]));
    }
    text += "*ELEMENT, TYPE=C3D10, ELSET=Eall\n";
    for (k, nodes) in tets.iter().enumerate() {
        text += &(k + 1).to_string();
        for &g in &GMSH_TO_CCX_TET10 {
            text += &format!(", {}", nodes[g]);
        }
        text.push('\n');
    }
    text += &face_sets(msh, &tets)?;
    Ok(text)
}

/// ccx reads at most 20 characters per number. The shortest exact form is used when it fits
/// (`38.5`, `6.661338147751e-16`); otherwise 13 significant digits, which always fit.
fn ccx_number(x: f64) -> String {
    [format!("{}", x), format!("{:e}", x)]
        .into_iter()
        .find(|s| s.len() <= CCX_NUMBER_WIDTH)
        .unwrap_or_else(|| format!("{:.12e}", x))
}

/// `N_F<n>` and `S_F<n>` for every CAD surface n, in surface order. A triangle is matched to the
/// tetrahedron face with the same corner nodes; its orientation follows the CAD surface, so it is
/// not used.
fn face_sets(msh: &Msh, tets: &[&Vec<u64>]) -> Result<String, String> {
    let key = |mut c: [u64; 3]| {
        c.sort_unstable();
        c
    };
    let mut tet_faces: HashMap<[u64; 3], (usize, usize)> = HashMap::with_capacity(tets.len() * 4);
    for (k, nodes) in tets.iter().enumerate() {
        for (f, [a, b, c]) in TET_FACE_CORNERS.iter().enumerate() {
            tet_faces.insert(key([nodes[*a], nodes[*b], nodes[*c]]), (k + 1, f + 1));
        }
    }
    let mut surfaces: Vec<&ElementBlock> = msh.blocks.iter().filter(|b| b.dim == 2 && b.element_type == GMSH_TRI6).collect();
    surfaces.sort_by_key(|b| b.entity);

    let mut text = String::new();
    for block in surfaces {
        let mut faces = Vec::with_capacity(block.elements.len());
        let mut nodes = Vec::with_capacity(block.elements.len() * 6);
        for (tag, tri) in &block.elements {
            let face = tet_faces
                .get(&key([tri[0], tri[1], tri[2]]))
                .ok_or_else(|| format!("triangle {} on surface {} is not a face of any tetrahedron", tag, block.entity))?;
            faces.push(*face);
            nodes.extend_from_slice(tri);
        }
        nodes.sort_unstable();
        nodes.dedup();
        faces.sort_unstable();
        text += &format!("*NSET, NSET=N_F{}\n", block.entity);
        for chunk in nodes.chunks(10) {
            text += &chunk.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
            text.push('\n');
        }
        text += &format!("*SURFACE, NAME=S_F{}, TYPE=ELEMENT\n", block.entity);
        for (element, face) in faces {
            text += &format!("{}, S{}\n", element, face);
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgx_core::{element_volume, read_inp_mesh};

    /// One 10-node tetrahedron on the unit corner, in Gmsh's node order: corners 1-4, then the
    /// mid-side nodes of edges 0-1, 1-2, 2-0, 3-0, 3-2, 3-1 (0-based corners). The nodes are split
    /// over two entity blocks, and a 6-node triangle sits on surface 7, as Gmsh writes them.
    const ONE_TET10: &str = "$MeshFormat
4.1 0 8
$EndMeshFormat
$Nodes
2 10 1 10
2 7 0 3
1
2
3
0 0 0
1 0 0
0 1 0
3 1 0 7
4
5
6
7
8
9
10
0 0 1
0.5 0 0
0.5 0.5 0
0 0.5 0
0 0 0.5
0 0.5 0.5
0.5 0 0.5
$EndNodes
$Elements
2 2 1 2
2 7 9 1
1 1 3 2 7 6 5
3 1 11 1
2 1 2 3 4 5 6 7 8 9 10
$EndElements
";

    fn coords(text: &str) -> std::collections::HashMap<u32, [f64; 3]> {
        let body = text.split("*NODE").nth(1).unwrap().split('*').next().unwrap();
        body.lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let v: Vec<&str> = l.split(',').map(str::trim).collect();
                (v[0].parse().unwrap(), [v[1].parse().unwrap(), v[2].parse().unwrap(), v[3].parse().unwrap()])
            })
            .collect()
    }

    /// ccx reads at most 20 characters per number on a *NODE line.
    #[test]
    fn every_coordinate_fits_in_20_characters_and_keeps_its_value() {
        let noisy = ONE_TET10
            .replacen("0 0 0\n", "6.661338147751002e-16 -1.2345678901234567e-15 -0.00012345678901234567\n", 1)
            .replacen("1 0 0\n", "-38.49999999999999 1.0000000000000002 -123456.78901234567\n", 1);
        let text = to_include(&parse(&noisy).unwrap(), "test").unwrap();
        let body = text.split("*NODE, NSET=Nall\n").nth(1).unwrap().split('*').next().unwrap();
        for line in body.lines() {
            for field in line.split(',').skip(1).map(str::trim) {
                assert!(field.len() <= 20, "{:?} has {} characters", field, field.len());
            }
        }
        let xyz = coords(&text);
        let want = [
            (1, [6.661338147751002e-16, -1.2345678901234567e-15, -0.00012345678901234567]),
            (2, [-38.49999999999999, 1.0000000000000002, -123456.78901234567]),
        ];
        for (node, p) in want {
            for k in 0..3 {
                let (got, want) = (xyz[&node][k], p[k]);
                assert!((got - want).abs() <= 1e-12 * want.abs(), "node {} coordinate {}: {} vs {}", node, k, got, want);
            }
        }
    }

    #[test]
    fn tet10_is_written_as_c3d10_in_calculix_node_order() {
        let text = to_include(&parse(ONE_TET10).unwrap(), "test").unwrap();
        assert!(
            text.contains("*ELEMENT, TYPE=C3D10, ELSET=Eall\n1, 1, 2, 3, 4, 5, 6, 7, 8, 10, 9\n"),
            "{}",
            text
        );

        // CalculiX C3D10: nodes 5-10 sit on edges 1-2, 2-3, 3-1, 1-4, 2-4, 3-4 (1-based positions).
        let xyz = coords(&text);
        let conn: Vec<u32> = text
            .lines()
            .skip_while(|l| !l.starts_with("*ELEMENT"))
            .nth(1)
            .unwrap()
            .split(',')
            .skip(1)
            .map(|t| t.trim().parse().unwrap())
            .collect();
        for (mid, (a, b)) in [(5, (1, 2)), (6, (2, 3)), (7, (3, 1)), (8, (1, 4)), (9, (2, 4)), (10, (3, 4))] {
            let (p, q, m) = (xyz[&conn[a - 1]], xyz[&conn[b - 1]], xyz[&conn[mid - 1]]);
            for k in 0..3 {
                assert_eq!(m[k], (p[k] + q[k]) / 2.0, "node {} is not the midpoint of corners {} and {}", mid, a, b);
            }
        }
    }

    #[test]
    fn the_include_reads_back_as_one_positive_c3d10() {
        let text = to_include(&parse(ONE_TET10).unwrap(), "test").unwrap();
        let path = std::env::temp_dir().join(format!("calculix-mcp-gmsh-msh-{}.inp", std::process::id()));
        std::fs::write(&path, &text).unwrap();
        let mesh = read_inp_mesh(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(mesh.warnings.is_empty(), "{:?}", mesh.warnings);
        assert_eq!((mesh.nodes.len(), mesh.element_types.as_slice()), (10, &["C3D10".to_string()][..]));
        assert_eq!(mesh.sets["EALL"].element_ids, [1]);
        let v = element_volume(&mesh, 0).unwrap();
        assert!((v - 1.0 / 6.0).abs() < 1e-12, "volume {}", v);
    }

    #[test]
    fn a_boundary_triangle_becomes_an_element_face_surface_and_a_node_set_named_after_its_cad_surface() {
        let text = to_include(&parse(ONE_TET10).unwrap(), "test").unwrap();
        assert!(text.contains("*NSET, NSET=N_F7\n1, 2, 3, 5, 6, 7\n"), "{}", text);
        assert!(text.contains("*SURFACE, NAME=S_F7, TYPE=ELEMENT\n1, S1\n"), "{}", text);
    }

    #[test]
    fn each_tet_face_is_matched_to_its_calculix_face_number_whatever_the_triangle_orientation() {
        // The other three faces on surfaces 2, 3 and 11, two of them listed in reverse orientation.
        let msh = ONE_TET10.replace(
            "2 2 1 2\n2 7 9 1\n1 1 3 2 7 6 5\n3 1 11 1\n2 1 2",
            "5 5 1 5\n2 7 9 1\n1 1 3 2 7 6 5\n2 3 9 1\n2 1 2 4 5 10 8\n2 11 9 1\n3 4 3 2 9 6 10\n2 2 9 1\n4 1 4 3 8 9 7\n3 1 11 1\n5 1 2",
        );
        let text = to_include(&parse(&msh).unwrap(), "test").unwrap();
        let sets = &text[text.find("*NSET, NSET=N_F").unwrap()..];
        assert_eq!(
            sets,
            "*NSET, NSET=N_F2\n1, 3, 4, 7, 8, 9\n*SURFACE, NAME=S_F2, TYPE=ELEMENT\n1, S4\n\
             *NSET, NSET=N_F3\n1, 2, 4, 5, 8, 10\n*SURFACE, NAME=S_F3, TYPE=ELEMENT\n1, S2\n\
             *NSET, NSET=N_F7\n1, 2, 3, 5, 6, 7\n*SURFACE, NAME=S_F7, TYPE=ELEMENT\n1, S1\n\
             *NSET, NSET=N_F11\n2, 3, 4, 6, 9, 10\n*SURFACE, NAME=S_F11, TYPE=ELEMENT\n1, S3\n"
        );
    }

    #[test]
    fn a_triangle_that_is_no_tet_face_is_refused() {
        let msh = ONE_TET10.replace("1 1 3 2 7 6 5", "1 1 3 9 7 6 5");
        assert!(to_include(&parse(&msh).unwrap(), "test").unwrap_err().contains("triangle 1 on surface 7"));
    }

    #[test]
    fn only_ascii_format_4_1_is_read() {
        assert!(parse(&ONE_TET10.replace("4.1 0 8", "2.2 0 8")).unwrap_err().contains("4.1"));
        assert!(parse(&ONE_TET10.replace("4.1 0 8", "4.1 1 8")).unwrap_err().contains("ASCII"));
    }

    #[test]
    fn a_mesh_without_tet10_is_refused() {
        let linear = ONE_TET10.replace("3 1 11 1\n2 1 2 3 4 5 6 7 8 9 10", "3 1 4 1\n2 1 2 3 4");
        assert!(to_include(&parse(&linear).unwrap(), "test").unwrap_err().contains("10-node"));
    }
}
