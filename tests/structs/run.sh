set -e

cargo run struct_tests.sus -o codegen.sv --top TestStructFields --top TestStructMemory --top TestStructBits

vivado -mode batch -source sim.tcl
