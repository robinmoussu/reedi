[
  (block_statements)
  (entry_point_declaration)
  (enum_declaration)
  (expression_statement)
  (for_statement)
  (if_statement)
  (return_statement)
  (type_declaration)
  (variable_declaration)
  (while_statement)
  (window_declaration)
] @statement

; The items of the blocks.
(block (_) @statement)
(block_statements (_) @statement)
(consequence_body (_) @statement)
(modify_block (_) @statement)
(source_file (_) @statement)
