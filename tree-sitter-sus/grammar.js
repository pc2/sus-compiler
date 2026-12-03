
// Makes a list of "item" fields
function sepSeq1(rule, sepChar) {
    const itemRule = field("item", rule);
    return seq(itemRule, repeat(seq(sepChar, itemRule)))
}

// Makes a list of "item" fields
function sepSeq(rule, sepChar) {
    return optional(sepSeq1(rule, sepChar))
}

// Makes a list of "item" fields
function newlineSepSeq($, rule) {
    return seq(
        optional($._linebreak),
        optional(seq(
            field('item', rule),
            repeat(seq(
                $._linebreak,
                field('item', rule)
            )),
            optional($._linebreak)
        ))
    )
}

// Makes a list of "item" fields. Used within brackets, so newlines are allowed on both sides of the commas, and a trailing comma is allowed
function commaSepSeq($, rule) {
    const lenientComma = seq(optional($._linebreak), ',', optional($._linebreak));
    return seq(
        optional($._linebreak),
        optional(seq(
            field('item', rule),
            repeat(seq(
                lenientComma,
                field('item', rule)
            )),
            optional(choice(
                $._linebreak,
                lenientComma
            ))
        ))
    )
}

const PREC = {
    part_select: 0,
    or: 1,
    xor: 2,
    and: 3,
    compare : 4,
    modulo : 5,
    shift: 6,
    additive: 7,
    multiplicative: 8,
    unary: 9,
    postscript_op : 10
}

module.exports = grammar({
    name: 'sus',

    rules: {
        // Top level structure

        source_file: $ => newlineSepSeq($, $.global_object),

        global_object: $ => seq(
            optional(field('extern_marker', choice('__builtin__', 'extern'))),
            // Because we want to reuse our "generative code", we parse them under the same umbrella. 
            // Their differences are their semantic meaning, and therefore what constructs are allowed in each
            // For instance, modules have no restrictions
            // Consts only contain generative code (with generative parameters they're similar to functions)
            // Struct defines types, and cannot contain non-generative operations. (Only non-generative declarations are allowed, these define the fields)
            field('object_type', choice('module', 'struct', $.const_and_type)),
            field('name', $.identifier),
            optional(field('template_declaration_arguments', $.template_declaration_arguments)),
            // `module M : int a -> bool b {}` declares the module's main interface
            optional(field('interface_ports', $.interface_ports)),
            optional($._linebreak),
            field('block', $.block)
        ),

        const_and_type: $ => seq(
            'const',
            field('const_type', $._type)
        ),

        // Template Declaration

        template_declaration_arguments: $ => seq(
            '#(',
            commaSepSeq($, choice(
                $.template_declaration_type,
                $.declaration,
                $.template_declaration_default
            )),
            ')'
        ),

        template_declaration_type: $ => seq(
            field('name', $.identifier)
        ),

        // `int SIZE = 5`: the value the parameter takes when no argument is given for it
        template_declaration_default: $ => seq(
            field('declaration', $.declaration),
            '=',
            optional($._linebreak),
            field('default_value', $._expression)
        ),

        // Statements

        block: $ => seq(
            '{',
            newlineSepSeq($, choice(
                $.block,
                $.decl_assign_statement,

                // Decls should only allow a single declaration, and cannot contain expressions,
                // but we allow some tolerance in the grammar here, so we can generate better errors after.
                $.assign_left_side,
                $.if_statement,
                $.for_statement,
                $.domain_declaration,
                $.clock_declaration,
                $.action_statement
            )),
            '}'
        ),

        decl_assign_statement: $ => seq(
            field('assign_left', $.assign_left_side),
            '=',
            optional($._linebreak),
            field('assign_value', $._expression)
        ),
        assign_left_side: $ => sepSeq1($.assign_to, $._comma),
        assign_to: $ => seq(
            optional(field('annotations', $.annotations)),
            optional(field('write_modifiers', $.write_modifiers)),
            field('expr_or_decl', choice(
                $.declaration,
                $._expression
            ))
        ),
        // `@keep` or `@ram_style("block")`. May be on the lines before the declaration it annotates
        annotations: $ => repeat1(seq(
            field('item', $.annotation),
            optional($._linebreak)
        )),
        annotation: $ => prec.right(seq( // Same conflict with the $._expression that comes after as reg_modifier
            '@',
            field('name', $.identifier),
            optional(field('value', $.parenthesis_expression))
        )),
        reg_modifier: $ => prec.right(seq( // Have to add prescedence because otherwise it conflicts with the $._expression that comes after
            'reg',
            optional(field('reg_param', $.parenthesis_expression))
        )),
        next_modifier: $ => prec.right(seq( // Have to add prescedence because otherwise it conflicts with the $._expression that comes after
            'next',
            optional(field('next_param', $.parenthesis_expression))
        )),
        write_modifiers: $ => repeat1(field('item', choice(
            $.reg_modifier,
            $.next_modifier,
            'initial'
        ))),

        _then_else_block: $ => seq(
            optional($._linebreak),
            field('then_block', $.block),
            // `}` newline `else` is ambiguous: an else branch, or an expression statement `else`. Prefer the else branch
            optional(prec.dynamic(1, seq(
                optional($._linebreak),
                field('else_block', $.else_block)
            )))
        ),

        if_statement: $ => seq(
            field('statement_type',choice(
                'when',
                'if'
            )),
            field('condition', $._expression),
            optional(field('conditional_bindings', $.interface_ports)),
            // The body is optional so that `when submod.` still parses while typing (for LSP completions). Flattening reports the missing block.
            optional($._statement_body)
        ),
        else_block: $ => seq(
            'else',
            optional($._linebreak),
            field('content', choice(
                $.block,
                $.if_statement
            ))
        ),
        for_statement: $ => seq(
            field('for_kw', 'for'),
            field('for_decl', $.declaration),
            'in',
            field('range', $.slice),
            optional($._linebreak),
            field('block', $.block)
        ),

        // Interfaces

        domain_declaration: $ => seq(
            'domain',
            field('name', $.identifier),
        ),

        clock_declaration: $ => seq(
            optional(field('output_clk', 'output')),
            'clock',
            field('name', $.identifier),
        ),

        action_statement: $ => seq(
            field('action_kind', choice('action', 'trigger', 'function')),
            field('name', $.identifier),
            optional(field('latency_specifier', $.latency_specifier)),
            optional(field('interface_ports', $.interface_ports)),
            optional($._statement_body)
        ),
        // `action x : int a\n{...}` or `when x\n{...}` is ambiguous: a body or a separate block statement. Prefer the body
        _statement_body: $ => prec.dynamic(1, $._then_else_block),

        interface_ports: $ => seq(
            ':',
            optional($._linebreak),
            choice(
                seq(
                    field('inputs', $.declaration_list),
                    optional($._interface_ports_output)
                ),
                $._interface_ports_output
            ),
        ),
        _interface_ports_output: $ => seq(
            optional($._linebreak),
            '->',
            optional($._linebreak),
            field('outputs', $.declaration_list)
        ),

        // Declarations

        declaration_list: $ => sepSeq1($.declaration, $._comma),

        declaration: $ => seq(
            optional(field('declaration_modifiers', $.declaration_modifiers)),
            field('type', $._type),
            field('name', $.identifier),
            optional(field('latency_specifier', $.latency_specifier))
        ),
        declaration_modifiers: $ => repeat1(field('item', choice(
            'split',
            'state',
            'gen',
            'input',
            'output'
        ))),

        latency_specifier: $ => seq(
            '\'',
            field('content', $._expression)
        ),

        // Types

        _type: $ => choice(
            $.template_global,
            $.array_type
        ),

        array_type: $ => seq(
            field('arr', $._type),
            field('arr_idx', $.array_type_bracket)
        ),

        // Expressions

        _expression: $ => choice(
            $.template_global,
            $.array_op,
            $.number,
            $.float,
            $.string,
            $.bool_array_literal,
            $.parenthesis_expression,
            $.unary_op,
            $.binary_op,
            $.func_call,
            $.field_access,
            $.array_list_expression,
            $.struct_literal
        ),

        unary_op: $ => prec(PREC.unary, seq(
            field('operator', choice('+', '-', '*', '!', '|', '&', '^')),
            field('right', $._expression)
        )),

        binary_op: $ => {
            const TABLE = [
                [PREC.or, '|'],
                [PREC.xor, '^'],
                [PREC.and, '&'],
                [PREC.compare, choice('==', '!=', '<', '<=', '>', '>=')],
                [PREC.modulo, 'mod'],
                [PREC.shift, choice('<<', '>>')],
                [PREC.additive, choice('+', '-')],
                [PREC.multiplicative, choice('*', '/', '%')],
            ];

            return choice(...TABLE.map(([precedence, operator]) => prec.left(precedence, seq(
                field('left', $._expression),
                field('operator', operator),
                optional($._linebreak),
                field('right', $._expression)
            ))));
        },

        array_op: $ => prec(PREC.postscript_op, seq(
            field('arr', $._expression),
            field('arr_idx', $.array_access_bracket_expression)
        )),

        func_call: $ => prec(PREC.postscript_op, seq(
            field('name', $._expression),
            field('arguments', $.parenthesis_expression_list)
        )),

        field_access: $ => prec(PREC.postscript_op, seq(
            field('left', $._expression),
            '.',
            optional(field('name', $.identifier))
        )),

        parenthesis_expression_list: $ => seq(
            '(',
            commaSepSeq($, $._expression),
            ')'
        ),

        parenthesis_expression: $ => seq(
            '(',
            optional($._linebreak),
            field('content', $._expression),
            optional($._linebreak),
            ')'
        ),

        array_type_bracket: $ => seq(
            '[',
            optional(seq(
                optional($._linebreak),
                field('content', $._expression),
                optional($._linebreak),
            )),
            ']',
        ),

        array_access_bracket_expression: $ => seq(
            '[',
            optional($._linebreak),
            choice(
                field('slice', $.slice),
                field('index', $._expression)
            ),
            optional($._linebreak),
            ']'
        ),
        
        slice: $ => seq(
            optional(field('index_a', $._expression)),
            prec(PREC.part_select, field('type', choice('..', '..=', '+..', '-..', '*..'))),
            optional(field('index_b', $._expression))
        ),

        // `[a, b, c]`, or with a default element that fills the remaining slots: `[a, b, v ...]`, `[v ...]`.
        // An array with a default takes its size from the context it's used in.
        // Like commaSepSeq, but the default element must be separated from the items by a comma.
        array_list_expression: $ => {
            const lenientComma = seq(optional($._linebreak), ',', optional($._linebreak));
            const item = field('item', $._expression);
            const defaultElem = seq(field('default', $._expression), '...', optional($._linebreak));
            return seq(
                '[',
                optional($._linebreak),
                optional(choice(
                    seq(
                        item,
                        repeat(seq(lenientComma, item)),
                        optional(choice(
                            seq(lenientComma, optional(defaultElem)),
                            $._linebreak
                        ))
                    ),
                    defaultElem
                )),
                ']'
            );
        },

        // `Complex {re: 1, im: x}`, `Vec #(T: type bool, N: 3) {data, valid: true}`. A field without value takes the local of the same name
        // `if X {a}` is ambiguous: an if with body `{a}`, or a struct literal `X {a}` as the condition. Prefer the body
        struct_literal: $ => prec.dynamic(-1, seq(
            field('name', $.template_global),
            field('fields', $.struct_literal_fields)
        )),

        struct_literal_fields: $ => seq(
            '{',
            commaSepSeq($, $.struct_literal_field),
            '}'
        ),

        struct_literal_field: $ => seq(
            field('name', $.identifier),
            optional(seq(
                ':',
                optional($._linebreak),
                field('value', $._expression)
            ))
        ),

        // Utilities

        namespace_list: $ => sepSeq1($.identifier, '::'),

        // myFunc #(T: type int, VAL: 2)
        template_global: $ => seq(
            optional(field('is_global_path', '::')),
            field('namespace_list', $.namespace_list),

            // Template
            optional(field('template_args', $.template_args))
        ),

        // A slice as template argument is the integer bounds shorthand: int#(0..256), int#(0..=255)
        template_args: $ => seq(
            '#(',
            commaSepSeq($, choice($.template_arg, $.slice)),
            ')'
        ),

        template_arg : $ => seq(
            field('name', $.identifier),
            optional(seq(
                ':',
                choice(
                    seq('type', field('type_arg', $._type)),
                    field('val_arg', $._expression)
                )
            )),
        ),

        identifier: $ => /[\p{Alphabetic}_][\p{Alphabetic}_\p{Decimal_Number}]*/,
        // Negative ints are instead handled by detecting a (unary_op "-" (number))
        number: $ => /\d[\d_]*/,
        // Negative floats are instead handled by detecting a (unary_op "-" (float))
        float: $ => /(\d[\d_]*)?\.\d[\d_]*([eE][-+]?\d[\d_]*)?d?/,
        string: $ => /\"(?:[^\\\"\n]|(?:\\.))*\"/,
        bool_array_literal: $ => /\d+'[\p{Alphabetic}_\p{Decimal_Number}]+/,
        /*bool_array_literal: $ => seq(
            optional(field("array_literal_size", $.number)),
            '\'',
            token.immediate(field("array_literal_data", /[\p{Alphabetic}\d_]+/))
        ),*/

        _comma: $ => seq(
            ',',
            optional($._linebreak)
        ),

        _linebreak: $ => repeat1('\n'), // For things that must be separated by at least one newline (whitespace after is to optimize gobbling up any extra newlines)

        // Extras
        
        // These must be kept in this order for precedence, so that
        // '///' is not interpreted as a single_line_comment of '/'
        doc_comment: $ => /\/\/\/[^\n]*/,
        single_line_comment: $ => /\/\/[^\n]*/,

        multi_line_comment: $ => /\/\*[^\*]*\*+([^\/\*][^\*]*\*+)*\//,
    },

    conflicts: $ => [
        [$._type, $._expression], // Just because LR(1) is too weak to resolve 'ident[] a' vs 'type_name[]'. Tree sitter resolves this itself with more expensive GLR. NOT a precedence relation. 

        // These allow newlines before optional continuations of a statement ('else', '->', an interface body).
        // On a newline LR(1) can't tell if the statement ends or continues, so GLR explores both until the next token.
        [$._then_else_block], // `}` newline `else`
        [$.action_statement], // `action x : int a` newline `{`
        [$.if_statement], // `when x` newline `{`
        [$.interface_ports], // `action x : int a` newline `->`
        [$._interface_ports_output],

        // `X {` after an expression position is either the name of a struct literal, or an expression followed by a block (`if X {`, `for int I in 0..X {`, `action a'X {`).
        // GLR explores both, the struct literal dies at the first thing that isn't a field.
        [$._expression, $.struct_literal],
    ],

    word: $=> $.identifier,

    extras: $ => [
        /[ \t\r]+/, // Non newline whitespace
        $.doc_comment,
        $.single_line_comment,
        $.multi_line_comment
    ]
});

