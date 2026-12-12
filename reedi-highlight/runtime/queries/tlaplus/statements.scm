[
  (bnf_rule)
  (case_arm)
  (conj_item)
  (constant_declaration)
  (definition_proof_step)
  (disj_item)
  (function_definition)
  (local_definition)
  (module_definition)
  (operator_declaration)
  (operator_definition)
  (other_arm)
  (pcal_definitions)
  (recursive_declaration)
  (statement_level)
  (variable_declaration)
] @statement

; The items of the blocks.
(pcal_algorithm_body (_) @statement)
(source_file (_) @statement)
(use_body (_) @statement)
