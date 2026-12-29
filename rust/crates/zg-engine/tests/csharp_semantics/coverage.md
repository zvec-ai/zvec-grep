# C# semantic regression coverage

The contract is a correct, visible target or an unresolved call when evidence is insufficient. Uncertainty must not select a shadowed name or discard unrelated proven references.

| Area | Positive cases | Isolation / uncertainty | Test |
| --- | --- | --- | --- |
| Entry scope | Forward top-level calls, nested statements, sibling local functions | Class members cannot use entry locals; own class member wins | `csharp_top_level_calls_have_an_isolated_owner` |
| Entry captures and members | Captured explicitly typed locals, partial Program static methods | Sibling blocks and other files cannot share entry locals | `csharp_entry_locals_and_program_members_keep_distinct_scopes` |
| Branch selection | True/false/elif, boolean expressions, calls inside active bodies | Inactive aliases and calls cannot answer | `csharp_conditional_aliases_and_calls_use_only_active_branches` |
| Unknown branches | Unrelated namespace retains its own alias | Conflicting unknown aliases remain unresolved | `csharp_unknown_conditional_aliases_do_not_guess_or_escape_namespace` |
| Unknown declarations | Keep symbols searchable | Conditional types, methods and forward local functions cannot supply certain targets | `csharp_unknown_declarations_cannot_supply_certain_targets` |
| Unknown namespace identity | Explicit global references retain the global target | Configuration-dependent namespaces cannot impersonate file-local global types | `csharp_unknown_namespace_does_not_impersonate_global_file_local_types` |
| Patterns | Property/positional/guard patterns, switch arms/sections and while loops | Unknown recursive/list/var/destructuring patterns block field fallback; explicit this uses field; closed scopes do not leak | `csharp_patterns_shadow_fields_with_known_or_unknown_types` |
| Project identity | Deep relative references, Windows separators, native output paths | Unrelated Update/Remove preserve valid references | `csharp_deep_project_references_ignore_unrelated_item_mutations` |
| Lookup precedence | Own declarations and explicit qualifiers remain usable | Unmodeled ordinary/static imports and base types block outer-scope decoys; inactive directives and sibling namespace blocks remain independent | `csharp_unmodeled_imports_and_bases_do_not_select_outer_decoys`, `csharp_lookup_barriers_preserve_nearer_and_explicit_names` |
| Query scopes | Explicit range-variable types, field access outside variable scope | Inferred from/let/join/into variables block field fallback; join sources and keys, continuations and nested queries keep separate scopes | `csharp_query_variables_block_fields_only_in_their_query_segment`, `csharp_query_explicit_types_and_join_keys_keep_their_scopes` |
| Query expression locals | Initial-source out variables remain visible; explicitly typed pattern/out variables resolve inside their clause | Implicit lambda locals cannot leak into a later clause or outside the query | `csharp_query_expression_locals_stay_in_their_implicit_lambda` |
| Qualified name heads | Bind the nearest type or namespace before looking up its members | An absent nested target cannot retry the same head in an outer scope or alias | `csharp_qualified_paths_bind_the_nearest_head_before_the_tail` |
| Qualified name visibility | Apply project and file-local preference to each enclosing type | A shadowed type cannot supply a nested member even when the full spelling matches | `csharp_qualified_paths_respect_file_local_head_precedence` |
| Type/namespace conflicts | Local namespace extends imported namespaces; local type shadows imported namespace | Imported type and namespace candidates cannot bypass the local prefix choice | `csharp_type_and_namespace_heads_obey_project_precedence` |
| Snapshot visibility | Global and aliased paths resolve after the hidden declaration is removed | A visible nested target cannot bypass an unfinished, deleting or failed parent-name candidate | `csharp_global_qualifiers_wait_for_hidden_parent_types` (resolver unit) |

Additional project-reader unit cases cover normalized identity, matching versus unrelated changes, ordering, disabled metadata and unknown expressions. Integration checks reopen persisted stores. Incremental source and project changes must agree with rebuilds.

Rebuilds clear rebuild-time invalidation evidence before publishing, so the regression harness queries the reopened store directly without a post-rebuild settle pass; a subsequent single-file mutation only invalidates what that mutation changed, so setup names cannot hide a missing dependency.

No full MSBuild evaluation, compiler type inference, ordinary namespace-import or inheritance resolution is promised. Unknown pattern types still declare names; unknown configuration must not become evidence of visibility. Invalid references to top-level locals and calls on unknown pattern types are deliberate negative fixtures, not compilable programs.

Unmodeled imports and base lists are explicit lookup barriers rather than permission to select an enclosing namesake. Query scopes follow the [C# query translation rules](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/language-specification/expressions#12233-query-expression-translation): join keys have separate range variables, and a continuation ends the previous query body.

Type/namespace prefix selection follows the local-declaration precedence described by [CS0435, CS0436 and CS0437](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/compiler-messages/using-directive-errors#namespace-and-type-naming-conflicts).

| Incremental contract | Changes | Test |
| --- | --- | --- |
| Source refresh equals rebuild | Conditional aliases true → false → unknown, with top-level local calls | `csharp_semantic_refresh_matches_rebuild` |
| Unchanged caller refresh equals rebuild | Target declarations true → false → unknown → true, caller file unchanged | `csharp_conditional_target_refresh_requeues_unchanged_callers` |
| Project refresh equals rebuild | Add/disable project references without editing callers | `csharp_project_reference_changes_requeue_unchanged_callers` |
| Partial inheritance refresh equals rebuild | Add/remove a base list in another partial declaration, caller file unchanged | `csharp_partial_base_changes_requeue_unchanged_callers` |
| Namespace refresh equals rebuild | Add/remove a dotted namespace in another file that shadows an outer alias | `csharp_dotted_namespace_changes_requeue_unchanged_alias_callers` |

Grammar inventory for local patterns: `declaration_pattern` and explicit `recursive_pattern` provide their written type; `var_pattern`, untyped `recursive_pattern`, `list_pattern`, `parenthesized_variable_designation` and `tuple_pattern` provide name occupancy without inferred types. Nested patterns are visited independently. Discards and property labels do not declare local variables.

Conditional evaluation recognizes boolean literals, parentheses, negation, conjunction, disjunction and equality. Build symbols (including source-defined symbols not evaluated by this index) are unknown. Branch activity is shared by entity, call and binding traversal; conditional declarations retain an explicit persisted uncertainty flag.
