// Generates two_blocks.step, a cad_mesh test part with two separate solids: two 10 mm cubes,
// 10 mm apart along x. cad_mesh meshes exactly one solid, so it must refuse this file.
// Regenerate from this folder with: gmsh two_blocks.geo -parse_and_exit
SetFactory("OpenCASCADE");
Box(1) = {0, 0, 0, 10, 10, 10};
Box(2) = {20, 0, 0, 10, 10, 10};
Save "two_blocks.step";
