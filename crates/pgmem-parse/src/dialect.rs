//! The SQL dialect pgmem parses: sqlparser's PostgreSQL dialect, with operators bound as
//! PostgreSQL's grammar (`gram.y`) binds them where sqlparser differs.
//!
//! - A sign binds tighter than any binary operator (`%right UMINUS`): `- a ^ 2` is `(- a) ^ 2`.
//! - Any other prefix operator binds like a generic operator (`qual_Op a_expr %prec Op`), looser
//!   than arithmetic: `~ a + 1` is `~ (a + 1)`.
//! - Comparisons do not associate (`%nonassoc '<' '>' '=' ...`): `a = b = c` is a syntax error.
//! - `NOT` and `CASE` are reserved words, never the name of a column. sqlparser tries them as one
//!   when what follows does not parse, which turned its recursion limit into a syntax error.
//! - `OPERATOR(schema.op)` can also stand before its only operand, and binds like a generic operator,
//!   whatever its name.
//! - A cast keeps where its `::` or `CAST` is (see [`cast_type`]).
//! - `CREATE` and `GRANT` are reserved words, an alias only after `AS`: after a view's query they start
//!   the next element of a `CREATE SCHEMA`.

use sqlparser::ast::{
    BinaryOperator, CastKind, ColumnDef, ColumnOption, DataType, Expr, GranteesType, Ident, ObjectNamePart, Statement, UnaryOperator,
};
use sqlparser::dialect::{Dialect, PostgreSqlDialect, Precedence};
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Location, Span, Token};
use std::any::TypeId;
use std::cell::Cell;
use std::iter::Peekable;
use std::str::Chars;

/// The precedence of a sign: above `COLLATE` (120), below a subscript (130) in
/// [`PostgreSqlDialect`]'s scale.
const SIGN_PREC: u8 = 125;

/// [`PostgreSqlDialect`] with PostgreSQL's operator binding (see the module docs).
#[derive(Debug)]
pub(crate) struct PgDialect;

const BASE: PostgreSqlDialect = PostgreSqlDialect {};

/// Methods without arguments that say whether the dialect has a feature.
macro_rules! delegate_flags {
    ($($name:ident)*) => { $(fn $name(&self) -> bool { BASE.$name() })* };
}

fn starts_schema_element(kw: &Keyword) -> bool {
    matches!(kw, Keyword::CREATE | Keyword::GRANT)
}

/// Between the parts of an operator's name in the prefix that [`prefix_operator`] reads. No SQL text has it.
const PART_SEPARATOR: char = '\0';

/// The operator that a prefixed expression of [`PgDialect`] starts with.
pub(crate) fn prefix_operator(prefix: &Ident) -> pgmem_ir::OperatorName {
    pgmem_ir::OperatorName::qualified(prefix.value.split(PART_SEPARATOR).map(str::to_owned).collect())
}

/// `ty` with `at`, where the `::` or `CAST` of a cast to it is: sqlparser's tree has no place for that, and
/// PostgreSQL no type like this one. [`cast_type`] reads it.
fn located_type(ty: DataType, at: Span) -> DataType {
    let name = Ident { value: String::new(), quote_style: None, span: at };
    DataType::Nested(vec![ColumnDef { name, data_type: ty, options: Vec::new() }])
}

/// The type a cast of [`PgDialect`] is to, and where its `::` or `CAST` is.
pub(crate) fn cast_type(ty: &DataType) -> (&DataType, Option<Location>) {
    match ty {
        DataType::Nested(columns) => match columns.as_slice() {
            [c] if c.name.value.is_empty() => (&c.data_type, Some(c.name.span.start)),
            _ => (ty, None),
        },
        _ => (ty, None),
    }
}

thread_local! {
    /// Whether the type after a `::` is being parsed by [`PgDialect::parse_data_type`], which that calls again.
    static IN_CAST: Cell<bool> = const { Cell::new(false) };
}

/// The parts of the name in `OPERATOR(schema.op)`, when that comes next, and how many tokens it has.
fn written_operator(parser: &Parser) -> Option<(Vec<String>, usize)> {
    let word = |t: &Token| matches!(t, Token::Word(w) if w.quote_style.is_none() && w.keyword == Keyword::OPERATOR);
    if !word(&parser.peek_nth_token_ref(0).token) || parser.peek_nth_token_ref(1).token != Token::LParen {
        return None;
    }
    let mut parts = Vec::new();
    let mut n = 2;
    while let Token::Word(w) = &parser.peek_nth_token_ref(n).token {
        if parser.peek_nth_token_ref(n + 1).token != Token::Period {
            return None;
        }
        parts.push(crate::ident(&w.to_ident(parser.peek_nth_token_ref(n).span)));
        n += 2;
    }
    // sqlparser splits the names it does not know (`@@@`).
    let mut op = String::new();
    let mut end = None;
    loop {
        let t = parser.peek_nth_token_ref(n);
        n += 1;
        if t.token == Token::RParen && !op.is_empty() {
            parts.push(op);
            return Some((parts, n));
        }
        let text = t.token.to_string();
        if !text.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)) || text.is_empty() || end.is_some_and(|e| e != t.span.start) {
            return None;
        }
        op.push_str(&text);
        end = Some(t.span.end);
    }
}

fn is_comparison(op: &BinaryOperator) -> bool {
    use BinaryOperator::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
    matches!(op, Eq | NotEq | Lt | Gt | LtEq | GtEq)
}

// A method a new sqlparser version adds must be delegated too: the lint finds it.
#[deny(clippy::missing_trait_methods)]
impl Dialect for PgDialect {
    /// sqlparser's own checks for its PostgreSQL dialect hold for this one.
    fn dialect(&self) -> TypeId {
        BASE.dialect()
    }

    fn parse_prefix(&self, parser: &mut Parser) -> Option<Result<Expr, ParserError>> {
        // sqlparser's limit is sized by measured frames; a build with larger ones ends here.
        if pgmem_types::stack::exceeded() {
            return Some(Err(ParserError::RecursionLimitExceeded));
        }
        if let Some((parts, tokens)) = written_operator(parser) {
            let mut prefix = Ident::new(parts.join(&PART_SEPARATOR.to_string()));
            prefix.span = parser.peek_token_ref().span;
            (0..tokens).for_each(|_| parser.advance_token());
            let operand = parser.parse_subexpr(self.prec_value(Precedence::PgOther));
            return Some(operand.map(|e| Expr::Prefixed { prefix, value: Box::new(e) }));
        }
        let (op, prec) = match parser.peek_token_ref().token {
            Token::Minus => (UnaryOperator::Minus, SIGN_PREC),
            Token::Plus => (UnaryOperator::Plus, SIGN_PREC),
            Token::Tilde => (UnaryOperator::BitwiseNot, self.prec_value(Precedence::PgOther)),
            Token::DoubleExclamationMark => (UnaryOperator::PGPrefixFactorial, self.prec_value(Precedence::PgOther)),
            Token::PGSquareRoot => (UnaryOperator::PGSquareRoot, self.prec_value(Precedence::PgOther)),
            Token::PGCubeRoot => (UnaryOperator::PGCubeRoot, self.prec_value(Precedence::PgOther)),
            Token::AtSign => (UnaryOperator::PGAbs, self.prec_value(Precedence::PgOther)),
            Token::Word(ref w) if w.quote_style.is_none() && w.keyword == Keyword::NOT => {
                parser.advance_token();
                return Some(parser.parse_not());
            }
            Token::Word(ref w) if w.quote_style.is_none() && w.keyword == Keyword::CASE => {
                parser.advance_token();
                return Some(parser.parse_case_expr());
            }
            Token::Word(ref w) if w.quote_style.is_none() && w.keyword == Keyword::CAST => {
                let at = parser.peek_token_ref().span;
                parser.advance_token();
                return Some(parser.parse_cast_expr(CastKind::Cast).map(|mut e| {
                    if let Expr::Cast { data_type, .. } = &mut e {
                        *data_type = located_type(std::mem::replace(data_type, DataType::Unspecified), at);
                    }
                    e
                }));
            }
            _ => return BASE.parse_prefix(parser),
        };
        parser.advance_token();
        Some(parser.parse_subexpr(prec).map(|e| Expr::UnaryOp { op, expr: Box::new(e) }))
    }

    fn parse_infix(&self, parser: &mut Parser, expr: &Expr, precedence: u8) -> Option<Result<Expr, ParserError>> {
        let next = parser.peek_token_ref();
        if matches!(next.token, Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq)
            && matches!(expr, Expr::BinaryOp { op, .. } if is_comparison(op))
        {
            let next = next.clone();
            return Some(parser.expected("no second comparison", next));
        }
        BASE.parse_infix(parser, expr, precedence)
    }

    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        BASE.is_delimited_identifier_start(ch)
    }

    fn is_nested_delimited_identifier_start(&self, ch: char) -> bool {
        BASE.is_nested_delimited_identifier_start(ch)
    }

    fn peek_nested_delimited_identifier_quotes(&self, chars: Peekable<Chars<'_>>) -> Option<(char, Option<char>)> {
        BASE.peek_nested_delimited_identifier_quotes(chars)
    }

    fn identifier_quote_style(&self, identifier: &str) -> Option<char> {
        BASE.identifier_quote_style(identifier)
    }

    fn ordered_bind_placeholder_style(&self) -> Option<sqlparser::dialect::BindPlaceholderStyle> {
        BASE.ordered_bind_placeholder_style()
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        BASE.is_identifier_start(ch)
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        BASE.is_identifier_part(ch)
    }

    fn is_custom_operator_part(&self, ch: char) -> bool {
        BASE.is_custom_operator_part(ch)
    }

    fn get_next_precedence(&self, parser: &Parser) -> Option<Result<u8, ParserError>> {
        BASE.get_next_precedence(parser)
    }

    fn get_next_precedence_default(&self, parser: &Parser) -> Result<u8, ParserError> {
        if written_operator(parser).is_some() {
            return Ok(self.prec_value(Precedence::PgOther));
        }
        BASE.get_next_precedence_default(parser)
    }

    fn parse_statement(&self, parser: &mut Parser) -> Option<Result<Statement, ParserError>> {
        BASE.parse_statement(parser)
    }

    fn parse_data_type(&self, parser: &mut Parser) -> Option<Result<DataType, ParserError>> {
        // Not in `parse_infix`, which only lends the operand: a copy of it can overflow the stack.
        let before = parser.get_current_token();
        if IN_CAST.take() || before.token != Token::DoubleColon {
            return BASE.parse_data_type(parser);
        }
        let at = before.span;
        IN_CAST.set(true);
        let ty = parser.parse_data_type();
        IN_CAST.set(false);
        Some(ty.map(|ty| located_type(ty, at)))
    }

    fn parse_column_option(&self, parser: &mut Parser) -> Result<Option<Result<Option<ColumnOption>, ParserError>>, ParserError> {
        BASE.parse_column_option(parser)
    }

    fn prec_value(&self, prec: Precedence) -> u8 {
        BASE.prec_value(prec)
    }

    fn prec_unknown(&self) -> u8 {
        BASE.prec_unknown()
    }

    fn between_low_bound_precedence(&self) -> u8 {
        BASE.between_low_bound_precedence()
    }

    fn is_interval_qualifier(&self, kw: Keyword) -> bool {
        BASE.is_interval_qualifier(kw)
    }

    fn is_reserved_for_identifier(&self, kw: Keyword) -> bool {
        BASE.is_reserved_for_identifier(kw)
    }

    fn get_reserved_keywords_for_select_item_operator(&self) -> &[Keyword] {
        BASE.get_reserved_keywords_for_select_item_operator()
    }

    fn get_reserved_grantees_types(&self) -> &[GranteesType] {
        BASE.get_reserved_grantees_types()
    }

    fn is_column_alias(&self, kw: &Keyword, parser: &mut Parser) -> bool {
        !starts_schema_element(kw) && BASE.is_column_alias(kw, parser)
    }

    fn is_select_item_alias(&self, explicit: bool, kw: &Keyword, parser: &mut Parser) -> bool {
        explicit || self.is_column_alias(kw, parser)
    }

    fn is_table_factor(&self, kw: &Keyword, parser: &mut Parser) -> bool {
        BASE.is_table_factor(kw, parser)
    }

    fn is_table_alias(&self, kw: &Keyword, parser: &mut Parser) -> bool {
        !starts_schema_element(kw) && BASE.is_table_alias(kw, parser)
    }

    fn is_table_factor_alias(&self, explicit: bool, kw: &Keyword, parser: &mut Parser) -> bool {
        explicit || self.is_table_alias(kw, parser)
    }

    fn supports_string_literal_column_alias(&self, explicit: bool) -> bool {
        BASE.supports_string_literal_column_alias(explicit)
    }

    fn supports_string_literal_table_alias(&self, explicit: bool) -> bool {
        BASE.supports_string_literal_table_alias(explicit)
    }

    fn is_identifier_generating_function_name(&self, ident: &Ident, name_parts: &[ObjectNamePart]) -> bool {
        BASE.is_identifier_generating_function_name(ident, name_parts)
    }

    fn is_custom_type_typed_string(&self, first_keyword: Keyword, qualified: bool) -> bool {
        BASE.is_custom_type_typed_string(first_keyword, qualified)
    }

    delegate_flags! {
        allow_extract_custom
        allow_extract_single_quotes
        convert_type_before_value
        describe_requires_table_keyword
        ignores_wildcard_escapes
        require_interval_qualifier
        requires_hash_comment_space
        requires_single_line_comment_whitespace
        support_map_literal_syntax
        supports_add_column_if_not_exists
        supports_aggregate_order_by_with_empty_args
        supports_aliased_function_args
        supports_alter_column_position
        supports_alter_column_type_using
        supports_alter_user_as_alter_role
        supports_approximate_percentile_disc
        supports_array_element_not_null
        supports_array_join_syntax
        supports_array_typedef_with_brackets
        supports_array_typedef_with_parentheses
        supports_array_typedef_without_element_type
        supports_asc_desc_in_column_definition
        supports_attach_partition_of
        supports_bang_not_operator
        supports_binary_kw_as_cast
        supports_bitwise_shift_operators
        supports_boolean_literals
        supports_cast_empty_data_type_to_unspecified
        supports_column_definition_trailing_commas
        supports_column_generic_options
        supports_comma_join_constraint
        supports_comma_separated_drop_column_list
        supports_comma_separated_set_assignments
        supports_comma_separated_trim
        supports_comment_on
        supports_comment_optimizer_hint
        supports_comparison_in_between_low_bound
        supports_connect_by
        supports_constraint_keyword_without_name
        supports_copy_from_stdin_data
        supports_create_group
        supports_create_index_with_clause
        supports_create_proc_syntax
        supports_create_role_if_not_exists
        supports_create_table_like_parenthesized
        supports_create_table_multi_schema_info_sources
        supports_create_table_select
        supports_create_table_using
        supports_create_view_comment_syntax
        supports_cross_join_constraint
        supports_cte_materialization
        supports_cte_without_as
        supports_data_type_collation
        supports_data_type_signed_suffix
        supports_data_type_zerofill_suffix
        supports_detach
        supports_detach_partition_of
        supports_dictionary_syntax
        supports_dollar_as_money_prefix
        supports_dollar_placeholder
        supports_double_ampersand_operator
        supports_double_eq_assignment
        supports_drop_group
        supports_empty_projections
        supports_end_transaction_modifier
        supports_eq_alias_assignment
        supports_exclude_constraint
        supports_execute_immediate
        supports_explain_with_utility_options
        supports_extract_comma_syntax
        supports_factorial_operator
        supports_filter_during_aggregation
        supports_from_first_insert
        supports_from_first_select
        supports_from_trailing_commas
        supports_geometric_types
        supports_global_in
        supports_group_by_expr
        supports_group_by_with_modifier
        supports_hash_comment
        supports_in_empty_list
        supports_in_table_expression
        supports_in_unparenthesized_expr
        supports_indexed_by
        supports_insert_format
        supports_insert_set
        supports_insert_table_alias
        supports_insert_table_function
        supports_insert_table_query
        supports_install
        supports_interpolate
        supports_interval_options
        supports_is_operator
        supports_key_column_option
        supports_lambda_functions
        supports_lambda_keyword_syntax
        supports_leading_comma_before_table_options
        supports_left_associative_joins_without_parens
        supports_limit_by
        supports_limit_comma
        supports_listen_notify
        supports_literal_prefix_in_qualified_name
        supports_load_data
        supports_load_extension
        supports_long_type_as_bigint
        supports_map_literal_with_angle_brackets
        supports_map_typedef_with_parentheses
        supports_map_value_not_null
        supports_match_against
        supports_match_recognize
        supports_multiline_comment_hints
        supports_named_fn_args_with_assignment_operator
        supports_named_fn_args_with_colon_operator
        supports_named_fn_args_with_eq_operator
        supports_named_fn_args_with_expr_name
        supports_named_fn_args_with_rarrow_operator
        supports_national_string_literal
        supports_nested_comments
        supports_non_decimal_integer_literals
        supports_notnull_operator
        supports_numeric_literal_underscores
        supports_numeric_prefix
        supports_object_name_double_dot_notation
        supports_optimize_table
        supports_order_by_all
        supports_order_by_using_operator
        supports_outer_join_operator
        supports_over_keyword_as_column_alias
        supports_parens_around_table_factor
        supports_parenthesized_set_variables
        supports_partiql
        supports_partition_by_after_order_by
        supports_pipe_operator
        supports_prewhere
        supports_projection_trailing_commas
        supports_quote_delimited_string
        supports_select_exclude
        supports_select_expr_star
        supports_select_format
        supports_select_item_multi_column_alias
        supports_select_modifiers
        supports_select_wildcard_except
        supports_select_wildcard_exclude
        supports_select_wildcard_ilike
        supports_select_wildcard_rename
        supports_select_wildcard_replace
        supports_select_wildcard_with_alias
        supports_semantic_view_table_factor
        supports_set_names
        supports_set_stmt_without_operator
        supports_settings
        supports_show_like_before_in
        supports_singular_value_keyword
        supports_space_separated_column_options
        supports_sql_option_without_value
        supports_stages
        supports_start_transaction_modifier
        supports_string_escape_constant
        supports_string_literal_backslash_escape
        supports_string_literal_column_names
        supports_string_literal_concatenation
        supports_string_literal_concatenation_with_newline
        supports_struct_literal
        supports_subquery_as_function_arg
        supports_table_hints
        supports_table_inheritance_markers
        supports_table_partitions
        supports_table_sample_before_alias
        supports_table_versioning
        supports_tilde_like_match_operator
        supports_top_before_distinct
        supports_trailing_commas
        supports_triple_quoted_string
        supports_try_convert
        supports_tuple_element_access
        supports_unicode_string_literal
        supports_unpivot_expr
        supports_unterminated_block_comments
        supports_update_order_by
        supports_user_host_grantee
        supports_values_as_table_factor
        supports_window_clause_named_window_reference
        supports_window_function_null_treatment_arg
        supports_with_fill
        supports_within_after_array_aggregation
        supports_xml_expressions

    }
}
