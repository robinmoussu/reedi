[
  (block_statement)
  (component_declaration_statement)
  (expression_statement)
  (for_statement)
  (function_definition)
  (if_statement)
  (include_directive)
  (main_component_definition)
  (pragma_directive)
  (return_statement)
  (signal_declaration_statement)
  (template_definition)
  (variable_declaration_statement)
  (while_statement)
] @statement

; The items of the blocks.
(function_body (_) @statement)
(source_file (_) @statement)
(template_body (_) @statement)
