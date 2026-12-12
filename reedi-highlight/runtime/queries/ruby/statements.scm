[
  (alias)
  (assignment)
  (body_statement)
  (destructured_left_assignment)
  (empty_statement)
  (if_modifier)
  (operator_assignment)
  (parenthesized_statements)
  (rescue_modifier)
  (rest_assignment)
  (undef)
  (unless_modifier)
  (until_modifier)
  (while_modifier)
] @statement

; The items of the blocks.
(begin_block (_) @statement)
(block_body (_) @statement)
(body_statement (_) @statement)
(end_block (_) @statement)
(parenthesized_statements (_) @statement)
(program (_) @statement)
