set -e

cargo run struct_tests.sus -o codegen.sv --top TestStructFields --top TestStructMemory --top TestStructBits --top TestStructLiterals

verilator --binary --timing -Wno-fatal --top-module struct_tests --Mdir /tmp/struct_tests_verilator harness.sv codegen.sv
/tmp/struct_tests_verilator/Vstruct_tests
