[
  (annotation_item)
  (block_item)
  (enum_definition)
  (friend_declaration)
  (function_definition)
  (let_statement)
  (macro_function_definition)
  (match_arm)
  (module_definition)
  (native_function_definition)
  (native_struct_definition)
  (struct_definition)
  (use_declaration)
] @statement

; The items of the blocks.
(block (_) @statement)
(module_body (_) @statement)
(source_file (_) @statement)
(spec_body (_) @statement)
