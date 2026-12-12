[
  (assignment_statement)
  (augmented_assignment_statement)
  (block_statement)
  (do_until_statement)
  (else_clause)
  (expression_statement)
  (if_statement)
  (import_statement)
  (let_statement)
  (primitive_statement)
  (repeat_statement)
  (return_statement)
  (while_statement)
] @statement

; The items of the blocks.
(contract_body (_) @statement)
(function_body (_) @statement)
(message_body (_) @statement)
(source_file (_) @statement)
(struct_body (_) @statement)
(trait_body (_) @statement)
