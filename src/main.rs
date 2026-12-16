//! steveql-fmt: an opinionated SQL formatter.
//!
//! Parsing is delegated to sqlparser (PostgreSQL dialect); layout is our own.

mod format;
mod funcs;
mod lsp;
mod scan;

/// The release version, which the release build takes from the git tag. Local
/// builds report `Cargo.toml`'s placeholder.
pub const VERSION: &str = match option_env!("STEVEQL_FMT_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::process::ExitCode;

use sqlparser::ast::{
    CreateFunctionBody, Expr, Statement, TableFactor, Value, VisitMut, VisitorMut,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

use format::Comment;
use scan::{
    has_ignore_directive, scan_not_equals, split_statements, swap_lock_strengths,
    swap_placeholders, terminate, ChunkKind, Scanner,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // `steveql-fmt lsp` runs the language server over stdio.
    if args.first().map(String::as_str) == Some("lsp") {
        return lsp::run();
    }

    let mut opts = Opts::default();
    let mut files = Vec::new();
    for arg in &args {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-w" | "--write" => opts.write = true,
            "-c" | "--check" => opts.check = true,
            other if other.starts_with('-') && other != "-" => {
                eprintln!("steveql-fmt: unknown option '{other}'");
                return ExitCode::from(2);
            }
            other => files.push(other.to_string()),
        }
    }

    if opts.write && opts.check {
        eprintln!("steveql-fmt: --write and --check are mutually exclusive");
        return ExitCode::from(2);
    }

    if files.is_empty() {
        return run_stdin(&opts);
    }
    run_files(&files, &opts)
}

#[derive(Default)]
struct Opts {
    write: bool,
    check: bool,
}

fn run_stdin(opts: &Opts) -> ExitCode {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        eprintln!("steveql-fmt: failed to read stdin");
        return ExitCode::FAILURE;
    }
    let (formatted, warning) = format_sql(&input);
    if let Some(w) = &warning {
        eprintln!("steveql-fmt: <stdin>: {w}");
    }
    if opts.check {
        return if formatted == input {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    print!("{formatted}");
    ExitCode::SUCCESS
}

fn run_files(files: &[String], opts: &Opts) -> ExitCode {
    let mut had_error = false;
    let mut needs_format = false;

    for path in files {
        let original = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("steveql-fmt: {path}: {e}");
                had_error = true;
                continue;
            }
        };

        let (formatted, warning) = format_sql(&original);
        if let Some(w) = &warning {
            eprintln!("steveql-fmt: {path}: {w}");
        }

        if opts.check {
            if formatted != original {
                eprintln!("steveql-fmt: {path}: not formatted");
                needs_format = true;
            }
        } else if opts.write {
            if formatted != original {
                if let Err(e) = std::fs::write(path, &formatted) {
                    eprintln!("steveql-fmt: {path}: {e}");
                    had_error = true;
                }
            }
        } else {
            print!("{formatted}");
        }
    }

    if had_error {
        ExitCode::FAILURE
    } else if needs_format {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Format a SQL document. Returns the formatted text (with a single trailing
/// newline) and an optional warning. SQL we can't parse (e.g. SQLMesh `MODEL`
/// blocks) is passed through unchanged with a warning, so a file is never
/// destroyed.
pub(crate) fn format_sql(input: &str) -> (String, Option<String>) {
    let (mut body, errors) = format_statements(input);
    body.push('\n');

    let warning = (!errors.is_empty()).then(|| {
        format!(
            "left {} statement(s) unchanged: {}",
            errors.len(),
            errors.join("; ")
        )
    });

    (body, warning)
}

/// Format each statement in `input`, joined by blank lines, with no trailing
/// newline. Also returns why each statement left unchanged was left that way.
pub(crate) fn format_statements(input: &str) -> (String, Vec<String>) {
    // Split into statements first and format each independently, so a file that
    // mixes formattable SQL with something we can't parse (e.g. a SQLMesh
    // `MODEL (...)` block) still gets the parts we understand formatted, with
    // the rest passed through unchanged.
    let mut pieces = Vec::new();
    let mut errors = Vec::new();
    // Comments that followed a statement's last code but came before its `;`.
    // A `;` after the code leaves them leading the next statement.
    let mut carried = String::new();
    for (text, terminated) in split_statements(input) {
        if text.trim().is_empty() {
            continue;
        }
        let (piece, err) = format_statement(&text);
        errors.extend(err);
        let piece = match carried.is_empty() {
            true => piece,
            false => format!("{}\n{piece}", std::mem::take(&mut carried)),
        };
        if terminated {
            let (stmt, after) = terminate(&piece);
            pieces.push(stmt);
            carried = after;
        } else {
            pieces.push(piece);
        }
    }
    if !carried.is_empty() {
        pieces.push(carried);
    }
    (pieces.join("\n\n"), errors)
}

/// Format a single statement chunk. Returns the formatted text (no trailing
/// newline or semicolon) and, if it couldn't be parsed or formatting it would
/// change what it means, why (the chunk is then passed through verbatim). A
/// statement under `-- steveql-fmt: ignore` is passed through without a
/// warning.
fn format_statement(chunk: &str) -> (String, Option<String>) {
    let trimmed = chunk.trim();
    if has_ignore_directive(trimmed) {
        return (trimmed.to_string(), None);
    }
    let (prepared, placeholders, keyed_locks) = prepare(trimmed);

    match Parser::parse_sql(&PostgreSqlDialect {}, &prepared) {
        Ok(statements) if !statements.is_empty() => {
            let fmt =
                format::Fmt::new(placeholders, collect_comments(trimmed), keyed_locks.clone());
            let body = statements
                .iter()
                .map(|s| fmt.statement(s))
                .collect::<Vec<_>>()
                .join("\n\n");
            // Restore not-equal spellings (and add 🤮 for `<>`) in source order.
            let formatted = format::voice_not_equal(&body, &scan_not_equals(trimmed));
            let warnings = fmt.take_warnings();
            // The layout is rebuilt from the parts of the AST the formatter
            // knows about, so anything it doesn't know would vanish. Re-parse
            // the result and refuse it unless it says the same thing.
            if !same_meaning(statements, &keyed_locks, &formatted) {
                return (
                    trimmed.to_string(),
                    Some("formatting it would have changed what it means".to_string()),
                );
            }
            (
                formatted,
                (!warnings.is_empty()).then(|| warnings.join("; ")),
            )
        }
        // Empty parse (e.g. a comment-only chunk) — pass through, no error.
        Ok(_) => (trimmed.to_string(), None),
        Err(e) => (trimmed.to_string(), Some(e.to_string())),
    }
}

/// Rewrite what sqlparser can't parse into what it can: placeholders into
/// sentinels, and `KEY` lock strengths into plain ones. Returns the SQL, the
/// original placeholders, and which lock clauses had a `KEY` strength.
fn prepare(src: &str) -> (String, Vec<String>, Vec<bool>) {
    let (swapped, placeholders) = swap_placeholders(src);
    let (prepared, keyed_locks) = swap_lock_strengths(&swapped);
    (prepared, placeholders, keyed_locks)
}

/// Whether `formatted` parses to the same statements as `original` (whose
/// lock clauses had the `KEY` strengths in `keyed_locks`), ignoring the
/// differences the style introduces on purpose.
fn same_meaning(original: Vec<Statement>, keyed_locks: &[bool], formatted: &str) -> bool {
    let (prepared, _, reparsed_locks) = prepare(formatted);
    match Parser::parse_sql(&PostgreSqlDialect {}, &prepared) {
        Ok(reparsed) => keyed_locks == reparsed_locks && canonical(original) == canonical(reparsed),
        Err(_) => false,
    }
}

/// Render statements for comparison, normalizing what the style rewrites
/// without changing meaning: keyword and function-name case (outside string
/// literals), `AS` before a table alias, `INNER` / `OUTER` in join keywords,
/// and the layout of a `LANGUAGE sql` function's body.
fn canonical(mut statements: Vec<Statement>) -> String {
    struct Normalize;
    impl VisitorMut for Normalize {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { alias: Some(a), .. }
            | TableFactor::Derived { alias: Some(a), .. } = factor
            {
                a.explicit = false;
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_statement(&mut self, stmt: &mut Statement) -> ControlFlow<()> {
            if let Statement::CreateFunction(cf) = stmt {
                let body = format::sql_function_body(cf).and_then(|src| {
                    let (prepared, _, _) = prepare(src);
                    let parsed = Parser::parse_sql(&PostgreSqlDialect {}, &prepared).ok()?;
                    Some(canonical(parsed))
                });
                if let (
                    Some(body),
                    Some(CreateFunctionBody::AsBeforeOptions {
                        body: Expr::Value(v),
                        ..
                    }),
                ) = (body, &mut cf.function_body)
                {
                    if let Value::DollarQuotedString(d) = &mut v.value {
                        d.value = body;
                    }
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _ = statements.visit(&mut Normalize);
    let text = statements
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join(";\n");
    let mut lowered = String::with_capacity(text.len());
    for chunk in Scanner::new(&text) {
        if chunk.kind == ChunkKind::Code {
            lowered.push_str(&chunk.text.to_lowercase());
        } else {
            lowered.push_str(chunk.text);
        }
    }
    lowered
        .replace(" inner join ", " join ")
        .replace(" left outer join ", " left join ")
        .replace(" right outer join ", " right join ")
}

/// Collect comments from the source with their line numbers, flagging those
/// that trail code on the same line. sqlparser drops comments from its AST, so
/// the formatter re-attaches these by source position.
fn collect_comments(src: &str) -> Vec<Comment> {
    let tokens = match Tokenizer::new(&PostgreSqlDialect {}, src).tokenize_with_location() {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut comments = Vec::new();
    let mut last_code_line: u64 = 0;
    for t in &tokens {
        match &t.token {
            Token::Whitespace(Whitespace::SingleLineComment { prefix, comment }) => {
                let text = format!("{}{}", prefix, comment.trim_end());
                comments.push(Comment {
                    line: t.span.start.line,
                    trailing: t.span.start.line == last_code_line,
                    leading: last_code_line == 0,
                    trails_end: false,
                    text,
                });
            }
            Token::Whitespace(Whitespace::MultiLineComment(c)) => {
                comments.push(Comment {
                    line: t.span.start.line,
                    trailing: t.span.start.line == last_code_line,
                    leading: last_code_line == 0,
                    trails_end: false,
                    text: format!("/*{c}*/"),
                });
            }
            Token::Whitespace(_) => {}
            _ => last_code_line = t.span.end.line,
        }
    }
    for c in &mut comments {
        c.trails_end = c.trailing && c.line == last_code_line;
    }
    comments
}

fn print_help() {
    println!(
        "steveql-fmt — an opinionated SQL formatter\n\n\
         USAGE:\n    steveql-fmt [OPTIONS] [FILES]...\n    steveql-fmt lsp\n\n\
         With no FILES, reads SQL from stdin and writes the result to stdout.\n\
         The `lsp` subcommand runs a formatting language server over stdio.\n\n\
         OPTIONS:\n\
         \x20   -w, --write    Rewrite the given files in place\n\
         \x20   -c, --check    Exit non-zero if any file is not already formatted\n\
         \x20   -h, --help     Show this help"
    );
    let _ = std::io::stdout().flush();
}
