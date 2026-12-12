[
  (assert_statement)
  (decl_statement)
  (enum_definition)
  (extern_unit_declaration)
  (match_arm)
  (reg_statement)
  (set_statement)
  (struct_definition)
  (unit_declaration)
  (unit_definition)
] @statement

; The items of the blocks.
(block (_) @statement)
(enum_body (_) @statement)
(match_block (_) @statement)
(source_file (_) @statement)
