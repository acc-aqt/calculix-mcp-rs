// Generates stepped_block.step, a cad_mesh test part with a step: a 40 x 10 mm block, 5 mm tall for
// x < 20 and 10 mm tall for x > 20. Its lower top face lies in the plane z = 5, so a cut at z = 5
// leaves an original face and a cut face side by side in that plane.
// Regenerate from this folder with: gmsh stepped_block.geo -parse_and_exit
SetFactory("OpenCASCADE");
Box(1) = {0, 0, 0, 20, 10, 5};
Box(2) = {20, 0, 0, 20, 10, 10};
BooleanUnion{ Volume{1}; Delete; }{ Volume{2}; Delete; }
Save "stepped_block.step";
