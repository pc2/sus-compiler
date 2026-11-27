`timescale 1ns / 1ps

// Testbenches for struct_tests.sus
//
// All testbenches drive their inputs on the falling clock edge, and check on the falling edge too,
// such that everything is stable around the rising edge where the DUT registers update.

////////////////////////////////////////////////////////////
// TestStructFields: structs built field by field, passed through a submodule and a latency register.
// Exhaustively checks a complex multiplication.
////////////////////////////////////////////////////////////
module struct_fields_test(output logic done);

logic clk = 0;
always #5 clk = !clk;

logic signed [3:0] a_re = 0, a_im = 0, b_re = 0, b_im = 0;
logic signed [8:0] prod_re, prod_im;
logic operands_equal;

TestStructFields dut(
    .clk,
    .a_re,
    .a_im,
    .b_re,
    .b_im,
    .prod_re,
    .prod_im,
    .operands_equal
);

int signed exp_re, exp_im;
int num_checked = 0;

initial begin
    done = 0;
    for (int ar = -8; ar < 8; ar++) begin
        for (int ai = -8; ai < 8; ai++) begin
            for (int br = -8; br < 8; br += 3) begin
                for (int bi = -8; bi < 8; bi++) begin
                    @(negedge clk);
                    a_re = 4'(ar);
                    a_im = 4'(ai);
                    b_re = 4'(br);
                    b_im = 4'(bi);
                    // The product is registered once
                    @(negedge clk);
                    exp_re = ar * br - ai * bi;
                    exp_im = ar * bi + ai * br;
                    if (prod_re !== 9'(exp_re) || prod_im !== 9'(exp_im)) begin
                        $fatal(1, "(%0d + %0di) * (%0d + %0di) gave %0d + %0di, expected %0d + %0di", ar, ai, br, bi, prod_re, prod_im, exp_re, exp_im);
                    end
                    if (operands_equal !== (ar == br && ai == bi)) begin
                        $fatal(1, "(%0d + %0di) == (%0d + %0di) gave %b", ar, ai, br, bi, operands_equal);
                    end
                    num_checked++;
                end
            end
        end
    end
    $display("struct_fields_test passed (%0d products)", num_checked);
    done = 1;
end

endmodule

////////////////////////////////////////////////////////////
// TestStructMemory: a state array of nested structs.
// Whole-struct writes, writes to a single field of one element, and reads of whole structs and of fields.
////////////////////////////////////////////////////////////
module struct_memory_test(output logic done);

logic clk = 0;
always #5 clk = !clk;

logic wr = 0, upd = 0;
logic [1:0] wr_idx = 0;
logic [7:0] key = 0;
logic [3:0] flags = 0;
logic signed [2:0] pair[0:1] = '{0, 0};
logic [0:0] upd_sel = 0;
logic signed [2:0] upd_v = 0;
logic [1:0] rd_idx = 0;

logic [7:0] rd_key;
logic [3:0] rd_flags;
logic signed [2:0] rd_pair[0:1];
logic rd_valid;

TestStructMemory dut(
    .clk,
    .wr,
    .upd,
    .wr_idx,
    .key,
    .flags,
    .pair,
    .upd_sel,
    .upd_v,
    .rd_idx,
    .rd_key,
    .rd_flags,
    .rd_pair,
    .rd_valid
);

// Reference model
logic [7:0] ref_key[4];
logic [3:0] ref_flags[4];
logic signed [2:0] ref_pair[4][2];
logic ref_valid[4];

int num_writes = 0, num_updates = 0, num_reads = 0;

always @(posedge clk) begin
    if (wr) begin
        ref_key[wr_idx] <= key;
        ref_flags[wr_idx] <= flags;
        ref_pair[wr_idx][0] <= pair[0];
        ref_pair[wr_idx][1] <= pair[1];
        ref_valid[wr_idx] <= 1;
        num_writes++;
    end
    if (upd) begin
        ref_pair[wr_idx][upd_sel] <= upd_v;
        ref_valid[wr_idx] <= 0;
        num_updates++;
    end
end

task automatic check_read();
    if (rd_key !== ref_key[rd_idx] || rd_flags !== ref_flags[rd_idx] || rd_valid !== ref_valid[rd_idx]
        || rd_pair[0] !== ref_pair[rd_idx][0] || rd_pair[1] !== ref_pair[rd_idx][1]) begin
        $fatal(1, "mem[%0d] read key=%0d flags=%b pair=(%0d, %0d) valid=%b, expected key=%0d flags=%b pair=(%0d, %0d) valid=%b at time %t",
            rd_idx, rd_key, rd_flags, rd_pair[0], rd_pair[1], rd_valid,
            ref_key[rd_idx], ref_flags[rd_idx], ref_pair[rd_idx][0], ref_pair[rd_idx][1], ref_valid[rd_idx], $time);
    end
    num_reads++;
endtask

initial begin
    done = 0;
    // The memory has no initial value, so first write every element
    for (int i = 0; i < 4; i++) begin
        @(negedge clk);
        wr = 1;
        wr_idx = 2'(i);
        key = 8'($urandom);
        flags = 4'($urandom);
        pair[0] = 3'($urandom);
        pair[1] = 3'($urandom);
    end
    @(negedge clk);
    wr = 0;

    repeat (5000) begin
        // Check what was read during the previous cycle, then pick new inputs
        check_read();
        wr = ($urandom_range(99) < 30);
        // A partial write in the same cycle as a whole write, to the same element, must win for its fields
        upd = ($urandom_range(99) < 40);
        wr_idx = 2'($urandom);
        key = 8'($urandom);
        flags = 4'($urandom);
        pair[0] = 3'($urandom);
        pair[1] = 3'($urandom);
        upd_sel = 1'($urandom);
        upd_v = 3'($urandom);
        rd_idx = 2'($urandom);
        @(negedge clk);
    end
    if (num_writes == 0 || num_updates == 0) $fatal(1, "Test did not exercise writes and updates");
    $display("struct_memory_test passed (%0d writes, %0d field updates, %0d reads)", num_writes, num_updates, num_reads);
    done = 1;
end

endmodule

////////////////////////////////////////////////////////////
// TestStructBits: the bit layout of a struct, and conversion to bits and back
////////////////////////////////////////////////////////////
module struct_bits_test(output logic done);

logic clk = 0;
always #5 clk = !clk;

logic [7:0] key = 0;
logic [3:0] flags = 0;
logic signed [2:0] pair[0:1] = '{0, 0};
logic valid = 0;

logic [18:0] bits;
logic round_trip_identical;

TestStructBits dut(
    .clk,
    .key,
    .flags,
    .pair,
    .valid,
    .bits,
    .round_trip_identical
);

logic [18:0] expected_bits;

initial begin
    done = 0;
    repeat (2000) begin
        @(negedge clk);
        key = 8'($urandom);
        flags = 4'($urandom);
        pair[0] = 3'($urandom);
        pair[1] = 3'($urandom);
        valid = 1'($urandom);
        #1;
        // First field in the most significant bits. Within an array, element 0 is in the least significant bits
        expected_bits = {key, flags, pair[1], pair[0], valid};
        if (bits !== expected_bits) $fatal(1, "ToBits gave %b, expected %b", bits, expected_bits);
        if (round_trip_identical !== 1) $fatal(1, "FromBits(ToBits(r)) != r for %b", bits);
    end
    $display("struct_bits_test passed");
    done = 1;
end

endmodule

////////////////////////////////////////////////////////////
// TestStructLiterals: structs built with struct literals
////////////////////////////////////////////////////////////
module struct_literals_test(output logic done);

logic clk = 0;
always #5 clk = !clk;

logic [7:0] key = 0;
logic [3:0] flags = 0;
logic signed [2:0] pair[0:1] = '{0, 0};
logic valid = 0;

logic [18:0] bits;
logic signed [3:0] c_re, c_im;
logic [18:0] held_bits;

TestStructLiterals dut(
    .clk,
    .key,
    .flags,
    .pair,
    .valid,
    .bits,
    .c_re,
    .c_im,
    .held_bits
);

logic [18:0] expected_bits;
logic [18:0] expected_held_bits;
logic held_known = 0;

initial begin
    done = 0;
    repeat (2000) begin
        @(negedge clk);
        key = 8'($urandom);
        flags = 4'($urandom);
        pair[0] = 3'($urandom);
        pair[1] = 3'($urandom);
        valid = 1'($urandom);
        #1;
        // Same layout as in struct_bits_test
        expected_bits = {key, flags, pair[1], pair[0], valid};
        if (bits !== expected_bits) $fatal(1, "Record literal gave %b, expected %b", bits, expected_bits);
        if (c_re !== -4'sd3 || c_im !== 4'(pair[0])) $fatal(1, "Complex literal gave %0d + %0di, expected -3 + %0di", c_re, c_im, pair[0]);
        if (held_known && held_bits !== expected_held_bits) $fatal(1, "held is %b, expected %b", held_bits, expected_held_bits);
        // held is updated at the next rising edge. flags[0] is the least significant bit
        if (valid) begin
            expected_held_bits = {key, 4'b1101, -3'sd2, 3'sd1, 1'b0};
            held_known = 1;
        end
    end
    $display("struct_literals_test passed");
    done = 1;
end

endmodule

module struct_tests;

logic struct_fields_done, struct_memory_done, struct_bits_done, struct_literals_done;

struct_fields_test struct_fields(.done(struct_fields_done));
struct_memory_test struct_memory(.done(struct_memory_done));
struct_bits_test struct_bits(.done(struct_bits_done));
struct_literals_test struct_literals(.done(struct_literals_done));

initial begin
    $display("Starting struct tests");
    wait (struct_fields_done && struct_memory_done && struct_bits_done && struct_literals_done);
    $display("All tests passed");
    $finish();
end

initial begin
    #10000000;
    $fatal(1, "Timeout");
end

endmodule
