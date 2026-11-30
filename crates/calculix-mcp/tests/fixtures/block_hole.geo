// Generates block_hole.step, the cad_mesh test part: a 40 x 30 x 10 mm block with a
// 4 mm radius bolt hole through it along z at (20, 15). Volume 12000 - 160 pi mm^3.
// Regenerate from this folder with: gmsh block_hole.geo -parse_and_exit
SetFactory("OpenCASCADE");
Box(1) = {0, 0, 0, 40, 30, 10};
Cylinder(2) = {20, 15, -1, 0, 0, 12, 4};
BooleanDifference(3) = { Volume{1}; Delete; }{ Volume{2}; Delete; };
Save "block_hole.step";
