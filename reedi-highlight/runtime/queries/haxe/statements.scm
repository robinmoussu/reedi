[
  (case_statement)
  (class_declaration)
  (conditional_statement)
  (declaration)
  (function_declaration)
  (import_statement)
  (interface_declaration)
  (package_statement)
  (preprocessor_statement)
  (throw_statement)
  (typedef_declaration)
  (using_statement)
  (variable_declaration)
] @statement

; The items of the blocks.
(block (_) @statement)
(module (_) @statement)
