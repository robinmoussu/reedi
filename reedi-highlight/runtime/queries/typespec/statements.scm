[
  (alias_statement)
  (augment_decorator_statement)
  (decorator_declaration_statement)
  (enum_statement)
  (function_declaration_statement)
  (import_statement)
  (interface_statement)
  (model_statement)
  (namespace_statement)
  (operation_signature_declaration)
  (operation_statement)
  (scalar_statement)
  (union_statement)
  (using_statement)
] @statement

; The items of the blocks.
(enum_body (_) @statement)
(interface_body (_) @statement)
(model_body (_) @statement)
(namespace_body (_) @statement)
(source_file (_) @statement)
(union_body (_) @statement)
