[
  (assert_statement)
  (assignment)
  (function_item)
  (include_statement)
  (module_item)
  (statement)
  (transform_chain)
  (use_statement)
  (var_declaration)
] @statement

; The items of the blocks.
(source_file (_) @statement)
(union_block (_) @statement)
