SetFactory("OpenCASCADE");
Geometry.OCCTargetUnit = "MM";
Merge "part.step";
volumes[] = Volume{:};
If (#volumes[] != 1)
  Error("the STEP file has %g solids; cad_mesh meshes exactly one solid", #volumes[]);
  Exit;
EndIf
Physical Volume(1) = {volumes[]};
surfaces[] = Surface{:};
For i In {0:#surfaces[]-1}
  Physical Surface(surfaces[i]) = {surfaces[i]};
EndFor
Geometry.OCCExportOnlyVisible = 1;
For i In {0:#surfaces[]-1}
  s = surfaces[i];
  area = Mass Surface{s};
  c[] = CenterOfMass Surface{s};
  Printf("%g %.17g %.17g %.17g %.17g", s, area, c[0], c[1], c[2]) >> "faces.txt";
  copy[] = Translate {0, 0, 0} { Duplicata { Surface{s}; } };
  Hide {:}
  Show { Surface{copy[0]}; }
  Save Sprintf("face_%g.brep", s);
  Recursive Delete { Surface{copy[0]}; }
EndFor
Show {:}
MeshSize{ PointsOf{ Volume{:}; } } = 4;
Mesh.MeshSizeMin = 0;
Mesh.MeshSizeMax = 4;
Mesh.ElementOrder = 2;
Mesh.SecondOrderLinear = 0;
Mesh.Binary = 0;
Mesh.MshFileVersion = 4.1;
