use anyhow::{Context, Result, anyhow, ensure};
use libcst_native::Arg;

use ruff_macros::{ViolationMetadata, derive_message_formats};
use ruff_python_ast::{self as ast, Expr};
use ruff_python_codegen::Stylist;
use ruff_python_literal::format::{FormatPart, FormatString, FromTemplate};
use ruff_python_parser::parse_expression;
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::Locator;
use crate::checkers::ast::Checker;
use crate::codes::Category;
use crate::cst::matchers::{match_call_mut, match_expression, transform_expression_text};
use crate::fix::codemods::CodegenStylist;
use crate::rules::pyflakes::format::FormatSummary;
use crate::{Edit, Fix, FixAvailability, Violation};

/// ## What it does
/// Checks for unnecessary positional indices in format strings.
///
/// ## Why is this bad?
/// In Python 3.1 and later, format strings can use implicit positional
/// references. For example, `"{0}, {1}".format("Hello", "World")` can be
/// rewritten as `"{}, {}".format("Hello", "World")`.
///
/// If the positional indices appear exactly in-order, they can be omitted
/// in favor of automatic indices to improve readability.
///
/// ## Example
/// ```python
/// "{0}, {1}".format("Hello", "World")  # "Hello, World"
/// ```
///
/// Use instead:
/// ```python
/// "{}, {}".format("Hello", "World")  # "Hello, World"
/// ```
///
/// This fix is marked as unsafe because:
/// - Comments attached to arguments are not moved, which can cause comments to mismatch the actual arguments.
/// - If arguments have side effects (e.g., print), reordering may change program behavior.
///
/// ## References
/// - [Python documentation: Format String Syntax](https://docs.python.org/3/library/string.html#format-string-syntax)
/// - [Python documentation: `str.format`](https://docs.python.org/3/library/stdtypes.html#str.format)
#[derive(ViolationMetadata)]
#[violation_metadata(stable_since = "v0.0.218", category = Category::Complexity)]
pub(crate) struct UnnecessaryPositionalStrFormatIndices;

impl Violation for UnnecessaryPositionalStrFormatIndices {
    const FIX_AVAILABILITY: FixAvailability = FixAvailability::Sometimes;

    #[derive_message_formats]
    fn message(&self) -> String {
        "Use implicit references for positional format fields".to_string()
    }

    fn fix_title(&self) -> Option<String> {
        Some("Remove explicit positional indices".to_string())
    }
}

/// UP030
pub(crate) fn unnecessary_positional_str_format_indices(
    checker: &Checker,
    call: &ast::ExprCall,
    summary: &FormatSummary,
) {
    // The format we expect is, e.g.: `"{0} {1}".format(...)`
    if summary.has_nested_parts {
        return;
    }
    if !summary.keywords.is_empty() {
        return;
    }
    if !summary.autos.is_empty() {
        return;
    }
    if summary.indices.is_empty() {
        return;
    }
    if (0..summary.indices.len()).any(|index| !summary.indices.contains(&index)) {
        return;
    }

    // If the positional indices aren't sequential (e.g., `"{1} {0}".format(1, 2)`), then we
    // need to reorder the function arguments; so we need to ensure that the function
    // arguments aren't splatted (e.g., `"{1} {0}".format(*foo)`), that there are a sufficient
    // number of them, etc.
    let arguments = if is_sequential(&summary.indices) {
        Arguments::Preserve
    } else {
        // Ex) `"{1} {0}".format(foo=1, bar=2)`
        if !call.arguments.keywords.is_empty() {
            return;
        }

        // Ex) `"{1} {0}".format(foo)`
        if call.arguments.args.len() < summary.indices.len() {
            return;
        }

        // Ex) `"{1} {0}".format(*foo)`
        if call
            .arguments
            .args
            .iter()
            .take(summary.indices.len())
            .any(Expr::is_starred_expr)
        {
            return;
        }

        Arguments::Reorder(&summary.indices)
    };

    let mut diagnostic =
        checker.report_diagnostic(UnnecessaryPositionalStrFormatIndices, call.range());
    diagnostic.try_set_fix(|| {
        generate_call(call, arguments, checker.locator(), checker.stylist())
            .map(|suggestion| Fix::unsafe_edit(Edit::range_replacement(suggestion, call.range())))
    });
}

/// Returns true if the indices are sequential.
fn is_sequential(indices: &[usize]) -> bool {
    indices.iter().enumerate().all(|(idx, value)| idx == *value)
}

/// Return the string literal on which a `.format` call operates.
fn format_literal(call: &ast::ExprCall) -> Option<&ast::ExprStringLiteral> {
    call.func
        .as_attribute_expr()?
        .value
        .as_string_literal_expr()
}

/// Remove only the positional indices, keeping the original literal tokens and escaping.
fn remove_specifiers(call: &ast::ExprCall, locator: &Locator) -> Result<String> {
    let literal = format_literal(call).context("Expected a format string literal")?;
    let mut content = String::new();
    let mut pieces = Vec::new();
    for part in literal.value.iter() {
        let range = part.content_range();
        let start = content.len();
        content.push_str(locator.slice(range));
        pieces.push((start..content.len(), range.start()));
    }
    let is_raw = literal
        .value
        .iter()
        .all(|part| part.flags.prefix().is_raw());
    let fields = FormatString::positional_field_ranges(&content, is_raw)?;
    ensure!(!fields.is_empty(), "Unable to identify format fields");

    let mut pieces = pieces.into_iter().peekable();
    let mut output = String::new();
    let mut cursor = call.start();
    for (field, index_len) in fields {
        while pieces
            .peek()
            .is_some_and(|(piece, _)| piece.end <= field.start)
        {
            pieces.next();
        }
        let (piece, start) = pieces.peek().context("Expected a format literal token")?;
        ensure!(
            field.end <= piece.end,
            "Format field spans multiple literal tokens"
        );
        let index_start = *start + TextSize::try_from(field.start - piece.start + 1)?;
        output.push_str(locator.slice(TextRange::new(cursor, index_start)));
        cursor = index_start + TextSize::try_from(index_len)?;
    }
    output.push_str(locator.slice(TextRange::new(cursor, call.end())));

    // Python string escapes can change where the actual format fields are. Check
    // the decoded template to ensure that only the explicit indices were removed.
    let parsed = parse_expression(&format!("({output})"))?;
    let updated = parsed
        .syntax()
        .body
        .as_call_expr()
        .and_then(format_literal)
        .context("Expected the rewritten format string literal")?;
    let mut expected = FormatString::from_raw_str(literal.value.to_str())?;
    for part in &mut expected.format_parts {
        if let FormatPart::Field { field_name, .. } = part {
            let index_len = field_name.bytes().take_while(u8::is_ascii_digit).count();
            field_name.drain(..index_len);
        }
    }
    ensure!(
        FormatString::from_raw_str(updated.value.to_str())? == expected,
        "Removing positional indices changed the format template"
    );
    Ok(output)
}

/// Return the corrected argument vector.
fn generate_arguments<'a>(arguments: &[Arg<'a>], order: &[usize]) -> Result<Vec<Arg<'a>>> {
    let mut new_arguments: Vec<Arg> = Vec::with_capacity(arguments.len());
    for (idx, given) in order.iter().enumerate() {
        // We need to keep the formatting in the same order but move the values.
        let values = arguments
            .get(*given)
            .ok_or_else(|| anyhow!("Failed to extract argument at: {given}"))?;
        let formatting = arguments
            .get(idx)
            .ok_or_else(|| anyhow!("Failed to extract argument at: {idx}"))?;
        let argument = Arg {
            value: values.value.clone(),
            comma: formatting.comma.clone(),
            equal: None,
            keyword: None,
            star: values.star,
            whitespace_after_star: formatting.whitespace_after_star.clone(),
            whitespace_after_arg: formatting.whitespace_after_arg.clone(),
        };
        new_arguments.push(argument);
    }
    Ok(new_arguments)
}

#[derive(Debug, Copy, Clone)]
enum Arguments<'a> {
    /// Preserve the arguments to the `.format(...)` call.
    Preserve,
    /// Reorder the arguments to the `.format(...)` call, based on the given
    /// indices.
    Reorder(&'a [usize]),
}

/// Returns the corrected function call.
fn generate_call(
    call: &ast::ExprCall,
    arguments: Arguments,
    locator: &Locator,
    stylist: &Stylist,
) -> Result<String> {
    let source_code = remove_specifiers(call, locator)?;
    let Arguments::Reorder(order) = arguments else {
        return Ok(source_code);
    };
    transform_expression_text(&source_code, |source_code| {
        let mut expression = match_expression(&source_code)?;
        let call = match_call_mut(&mut expression)?;
        call.args = generate_arguments(&call.args, order)?;
        Ok(expression.codegen_stylist(stylist))
    })
}
