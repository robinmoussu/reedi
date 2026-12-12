[
  (assignment)
  (class_declaration)
  (destructuring_declaration)
  (do_while_statement)
  (for_statement)
  (function_declaration)
  (multi_variable_declaration)
  (object_declaration)
  (property_declaration)
  (statements)
  (variable_declaration)
  (while_statement)
] @statement

; The items of the blocks.
(catch_block (_) @statement)
(class_body (_) @statement)
(control_structure_body (_) @statement)
(enum_class_body (_) @statement)
(source_file (_) @statement)
(statements (_) @statement)
