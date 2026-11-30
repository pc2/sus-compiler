# Simulate with Vivado

create_project -force struct_tests /tmp/struct_tests -part xc7vx485tffg1157-1

add_files harness.sv
add_files codegen.sv

set_property top struct_tests [get_filesets sim_1]
set_property top_lib xil_defaultlib [get_filesets sim_1]
launch_simulation
run all
