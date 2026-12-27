//! Bazel 9.3's Starlark scanner and parser, for their syntax errors only
//! (B107; docs/STARLARK_VENDOR.md "Syntax errors").
//!
//! starlark-rust parses every BUILD and `.bzl` file natively; when it
//! rejects one, its own message (`error: Parse error: …`, at the token its
//! LALRPOP grammar stopped at) is not Bazel's. This module re-reads the
//! file the way Bazel does — net/starlark/java/syntax/Lexer.java and
//! Parser.java, ported statement by statement with their error recovery
//! (recoveryMode, syncTo/syncPast, at most five parser errors) but without
//! building a syntax tree — and returns Bazel's errors in Bazel's order,
//! each at its offset (FileLocations: line and column counted in chars).
//!
//! What the passes over Bazel's syntax tree report is recorded on the way:
//! for a BUILD file that parsed, DotBazelFileSyntaxChecker's rejections
//! (`def`, `lambda`, `for`, `if`, `*args`/`**kwargs`); for a `.bzl` file
//! (whose Resolver runs whether or not it parsed), the Resolver's checks
//! that need no environment: load statements first and at top level,
//! `return`/`break`/`continue` placement, top-level `if`/`for`, call
//! argument order, and `contains syntax errors` for each misparsed
//! expression it resolves (Parser.makeErrorExpression's identifiers).
//! Name resolution (`name 'x' is not defined`) needs the predeclared
//! environment and is not reproduced. Options are Bazel's per file kind:
//! BUILD files without type syntax (PackageFunction), `.bzl` files with it,
//! tolerating any type expression (BzlCompileFunction under the default
//! `--experimental_starlark_type_syntax`).

/// One error, as Bazel reports it: `LOCATION: MESSAGE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// The offset in chars (Java's `char` index; FileLocations).
    pub offset: usize,
    pub line: usize,
    pub column: usize,
    pub message: String,
}

/// Which file is read, and so with which options and passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A BUILD file: parse errors, else DotBazelFileSyntaxChecker's, else
    /// the Resolver's (PackageFunction.compileBuildFile).
    Build,
    /// A `.bzl` file: parse errors, then the Resolver's
    /// (BzlCompileFunction, Program.compileFile).
    Bzl,
}

/// Bazel's errors for `source` read as `kind`, in Bazel's order (empty
/// when Bazel would accept the file, as far as this port tells).
pub fn errors(source: &str, kind: FileKind) -> Vec<SyntaxError> {
    let buffer: Vec<char> = source.chars().collect();
    let bzl = kind == FileKind::Bzl;
    let mut parser = Parser::new(Lexer::new(buffer, bzl), bzl);
    parser.parse_file_input();
    if parser.overflow {
        return Vec::new();
    }
    let Parser { lexer, facts, .. } = parser;
    let mut errors: Vec<(usize, String)> = lexer.errors;
    match kind {
        FileKind::Build => {
            if errors.is_empty() {
                errors = build_file_errors(&facts);
            }
            if errors.is_empty() {
                errors = resolver_errors(&facts, false);
            }
        }
        FileKind::Bzl => errors.extend(resolver_errors(&facts, true)),
    }
    let locations = &lexer.locations;
    errors
        .into_iter()
        .map(|(offset, message)| {
            let (line, column) = locations.at(offset);
            SyntaxError {
                offset,
                line,
                column,
                message: printed_message(&message),
            }
        })
        .collect()
}

/// A message as Bazel prints it: its chars (the file's Latin-1 chars,
/// [`errors`]) written as ISO-8859-1 bytes (blaze.cc), so a UTF-8 sequence
/// of the file prints as itself (`syntax error at '"é"'`). A byte that is
/// not part of one (`invalid character: 'Ã'`, the first byte of `é` alone)
/// prints as U+FFFD: genuine writes the raw byte, which a `String` cannot
/// hold (declared, docs/STARLARK_VENDOR.md "Syntax errors").
fn printed_message(message: &str) -> String {
    if message.is_ascii() {
        return message.to_owned();
    }
    let mut bytes = Vec::with_capacity(message.len());
    for c in message.chars() {
        match u8::try_from(u32::from(c)) {
            Ok(byte) => bytes.push(byte),
            Err(_) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Bazel's report of a file starlark-rust rejected, read as `kind` at
/// `path`: its errors as events (`PATH:LINE:COLUMN: MESSAGE`, one per
/// line); None when the port finds none (native's message stands).
pub fn report(path: &str, source: &str, kind: FileKind) -> Option<String> {
    render(path, &errors(source, kind))
}

/// `errors` of the file at `path` as events ([`report`]); None without
/// errors.
pub fn render(path: &str, errors: &[SyntaxError]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    Some(
        errors
            .iter()
            .map(|error| format!("{path}:{}:{}: {}", error.line, error.column, error.message))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The stack of a thread that parses, compiles, evaluates or drops Starlark
/// (B109): the vendored parser's `MAX_NESTING` bounds a tree's height to
/// what evaluates on 8 MiB with room to spare (docs/STARLARK_VENDOR.md
/// "Deep nesting"); the threads bazel-rs starts for it have 16 MiB (the
/// main thread has the platform's 8 MiB).
pub const STARLARK_STACK: usize = 16 << 20;

/// `scope.spawn(f)` on a thread of [`STARLARK_STACK`]: one that can reach
/// Starlark (B109).
pub(crate) fn spawn_scoped<'scope, 'env, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: impl FnOnce() -> T + Send + 'scope,
) -> std::thread::ScopedJoinHandle<'scope, T> {
    std::thread::Builder::new()
        .stack_size(STARLARK_STACK)
        .spawn_scoped(scope, f)
        .expect("failed to spawn thread")
}

/// Bazel's report of a file nested deeper than its parser's stack (B109):
/// Parser.parseFile catches the StackOverflowError (Parser.java:1371-1390)
/// and reports it at the current token, followed by the Java stack trace
/// (not reproduced: declared, docs/STARLARK_VENDOR.md "Deep nesting").
/// Natively the vendored parser stops at its nesting limit and reports
/// `ErrorKind::StackOverflow` at `offset` (bytes of the `source` it parsed;
/// a column counts the Latin-1 chars Bazel lexes: the bytes of a UTF-8
/// source, the chars of one `latin1` decoded already).
pub fn stack_overflow(path: &str, source: &str, offset: usize, latin1: bool) -> SyntaxError {
    let mut offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let line = &before[line_start..];
    SyntaxError {
        offset,
        line: before.matches('\n').count() + 1,
        column: if latin1 {
            line.chars().count()
        } else {
            line.len()
        } + 1,
        message: format!(
            "internal error: stack overflow in Starlark parser. Please report the bug and include the text of {path}."
        ),
    }
}

/// Bazel's errors for a file starlark-rust's parser rejected with `error`
/// (read as `kind` at `path` from `source`, the text it parsed: the file's
/// UTF-8, or its Latin-1 chars when `latin1`): the stack overflow of a file
/// nested too deep ([`stack_overflow`]), else the port's ([`errors`] of the
/// file's Latin-1 chars).
pub fn rejected(
    path: &str,
    source: &str,
    latin1: bool,
    kind: FileKind,
    error: &starlark::Error,
) -> Vec<SyntaxError> {
    if matches!(error.kind(), starlark::ErrorKind::StackOverflow(_)) {
        let offset = error
            .span()
            .map_or(source.len(), |span| span.span.begin().get() as usize);
        return vec![stack_overflow(path, source, offset, latin1)];
    }
    if latin1 {
        errors(source, kind)
    } else {
        errors(&crate::host_os::latin1_text(source.as_bytes()), kind)
    }
}

/// A BUILD file that does not parse (or that DotBazelFileSyntaxChecker
/// rejects): Bazel creates its package with errors and without targets
/// (PackageFunction.compileBuildFile's errors as events). Recorded by the
/// package's load, read where its targets are looked up or its patterns
/// expanded (crate::engine's package_error_message, `query`).
#[derive(Clone, Debug)]
pub struct BuildReport {
    /// PackageIdentifier.toString (`pkg`, `@@repo//pkg`).
    pub package: String,
    /// The BUILD file's path (`defined by PATH`).
    pub build_file: String,
    /// The first error's message (`package contains errors: PKG: MESSAGE`).
    pub first_message: String,
    /// The errors as the load reported them ([`render`]).
    pub events: String,
}

/// The recorded [`BuildReport`]s by (package, BUILD file path) — one file
/// can be two packages' (a repository whose directory is inside
/// another's) — and the keys of each events text.
#[derive(Default)]
struct BuildReports {
    reports: std::collections::HashMap<(String, String), BuildReport>,
    by_events: std::collections::HashMap<String, Vec<(String, String)>>,
}

static BUILD_REPORTS: std::sync::LazyLock<std::sync::Mutex<BuildReports>> =
    std::sync::LazyLock::new(Default::default);

/// Record `report`, its package's BUILD file errors.
pub fn record_build_report(report: BuildReport) {
    let mut reports = BUILD_REPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (report.package.clone(), report.build_file.clone());
    let keys = reports.by_events.entry(report.events.clone()).or_default();
    if !keys.contains(&key) {
        keys.push(key.clone());
    }
    reports.reports.insert(key, report);
}

/// The recorded report whose errors are `events` (a load's error): the
/// package's `wanted` accepts (its PackageIdentifier.toString), else the
/// only one recorded with them.
pub fn build_report(events: &str, wanted: impl Fn(&str) -> bool) -> Option<BuildReport> {
    let reports = BUILD_REPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let keys = reports.by_events.get(events)?;
    let key = match keys.iter().find(|(package, _)| wanted(package)) {
        Some(key) => key,
        None if keys.len() == 1 => &keys[0],
        None => return None,
    };
    reports
        .reports
        .get(key)
        .filter(|report| report.events == events)
        .cloned()
}

/// The label of `target` in `package` (PackageIdentifier.toString's form,
/// [`BuildReport::package`]) as Label.toString prints it.
pub fn package_label(package: &str, target: &str) -> String {
    match package.strip_prefix("@@") {
        Some(_) => format!("{package}:{target}"),
        None => format!("//{package}:{target}"),
    }
}

/// A `.bzl` file that does not compile (BzlCompileFunction): its events,
/// then `compilation of module 'PATH' failed` (the label as a path
/// fragment, `pkg/defs.bzl`; ` (internal)` for @_builtins).
pub fn bzl_failure(events: &str, module_path: &str) -> String {
    format!("{events}\ncompilation of module '{module_path}' failed")
}

/// A BUILD file's load of a `.bzl` file that does not compile: Bazel's
/// `error loading package 'PKG': compilation of module … failed` after the
/// module's events (BuildFileContainsErrorsException); other errors
/// unchanged.
pub fn package_load_failure(error: String, package: &str) -> String {
    let Some((events, last)) = error.rsplit_once('\n') else {
        return error;
    };
    if last.starts_with("compilation of module '") && last.ends_with("' failed") {
        format!("{events}\nerror loading package '{package}': {last}")
    } else {
        error
    }
}

/// The syntax tree facts the BUILD checks and the Resolver read.
#[derive(Clone, Debug, Default)]
struct Facts {
    /// DotBazelFileSyntaxChecker's reports, in visitor order (a `def` or
    /// `lambda` prunes what is below it).
    build_checks: Vec<(usize, BuildCheck)>,
    /// The Resolver's reports, in visitor order (`None`: cancelled, a
    /// misparsed expression that turned out a binding, not a use).
    resolver: Vec<Option<(usize, String)>>,
    /// Top-level statements (Resolver.checkLoadAfterStatement): their
    /// offset and kind.
    statements: Vec<(usize, StatementKind)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildCheck {
    Def,
    Lambda,
    For,
    If,
    Star,
    StarStar { literal_dict: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatementKind {
    Load,
    /// A string literal expression statement (a docstring: ignored).
    Docstring,
    Other,
}

/// DotBazelFileSyntaxChecker("BUILD files", canLoadBzl=true).
fn build_file_errors(facts: &Facts) -> Vec<(usize, String)> {
    const WHERE: &str = "BUILD files";
    let mut errors = Vec::new();
    for (offset, check) in &facts.build_checks {
        match check {
            BuildCheck::Def | BuildCheck::Lambda => errors.push((
                *offset,
                format!(
                    "functions may not be defined in {WHERE}. You may move the function to a .bzl file and load it."
                ),
            )),
            BuildCheck::For => errors.push((
                *offset,
                format!(
                    "`for` statements are not allowed in {WHERE}. You may inline the loop, move it to a function definition (in a .bzl file), or as a last resort use a list comprehension."
                ),
            )),
            BuildCheck::If => errors.push((
                *offset,
                format!(
                    "`if` statements are not allowed in {WHERE}. You may move conditional logic to a function definition (in a .bzl file), or use an `if` expression for simple cases."
                ),
            )),
            BuildCheck::Star => errors.push((
                *offset,
                format!("*args arguments are not allowed in {WHERE}. Pass the arguments in explicitly."),
            )),
            BuildCheck::StarStar { literal_dict } => {
                errors.push((
                    *offset,
                    format!(
                        "**kwargs arguments are not allowed in {WHERE}. Pass the arguments in explicitly."
                    ),
                ));
                if !literal_dict {
                    errors.push((
                        *offset,
                        format!("**kwargs arguments must be a literal dict in {WHERE}."),
                    ));
                }
            }
        }
    }
    errors
}

/// The Resolver's environment-free checks: with `load_first`
/// (requireLoadStatementsFirst, `.bzl` files) the load order first, then
/// the rest in visitor order.
fn resolver_errors(facts: &Facts, load_first: bool) -> Vec<(usize, String)> {
    let mut errors = Vec::new();
    if load_first {
        let mut first: Option<usize> = None;
        for (offset, kind) in &facts.statements {
            match kind {
                StatementKind::Docstring => {}
                StatementKind::Load => {
                    if let Some(first) = first {
                        errors.push((
                            *offset,
                            "load statements must appear before any other statement".to_owned(),
                        ));
                        errors.push((first, "\tfirst non-load statement appears here".to_owned()));
                    }
                }
                StatementKind::Other => {}
            }
            if first.is_none() && *kind == StatementKind::Other {
                first = Some(*offset);
            }
        }
    }
    errors.extend(facts.resolver.iter().flatten().cloned());
    errors
}

/// FileLocations: line starts by char offset.
struct Locations {
    starts: Vec<usize>,
}

impl Locations {
    fn new(buffer: &[char]) -> Self {
        let mut starts = vec![0];
        for (index, c) in buffer.iter().enumerate() {
            if *c == '\n' {
                starts.push(index + 1);
            }
        }
        Self { starts }
    }

    /// (line, column), both from 1; `offset` may be the end of the file.
    fn at(&self, offset: usize) -> (usize, usize) {
        let line = self.starts.partition_point(|start| *start <= offset);
        (line, offset - self.starts[line - 1] + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok {
    Ampersand,
    AmpersandEquals,
    And,
    As,
    Assert,
    Break,
    Caret,
    CaretEquals,
    Cast,
    Class,
    Colon,
    Comma,
    Continue,
    Def,
    Del,
    DocCommentBlock,
    DocCommentTrailing,
    Dot,
    Elif,
    Ellipsis,
    Else,
    Eof,
    Equals,
    EqualsEquals,
    Except,
    Finally,
    Float,
    For,
    From,
    Global,
    Greater,
    GreaterEquals,
    GreaterGreater,
    GreaterGreaterEquals,
    Identifier,
    If,
    Illegal,
    Import,
    In,
    Indent,
    Int,
    Is,
    Isinstance,
    Lambda,
    Lbrace,
    Lbracket,
    Less,
    LessEquals,
    LessLess,
    LessLessEquals,
    Load,
    Lparen,
    Minus,
    MinusEquals,
    Newline,
    Nonlocal,
    Not,
    NotEquals,
    NotIn,
    Or,
    Outdent,
    Pass,
    Percent,
    PercentEquals,
    Pipe,
    PipeEquals,
    Plus,
    PlusEquals,
    Raise,
    Rarrow,
    Rbrace,
    Rbracket,
    Return,
    Rparen,
    Semi,
    Slash,
    SlashEquals,
    SlashSlash,
    SlashSlashEquals,
    Star,
    StarEquals,
    StarStar,
    String,
    Tilde,
    Try,
    While,
    With,
    Yield,
}

impl Tok {
    /// TokenKind.toString.
    fn name(self) -> &'static str {
        use Tok::*;
        match self {
            Ampersand => "&",
            AmpersandEquals => "&=",
            And => "and",
            As => "as",
            Assert => "assert",
            Break => "break",
            Caret => "^",
            CaretEquals => "^=",
            Cast => "cast",
            Class => "class",
            Colon => ":",
            Comma => ",",
            Continue => "continue",
            Def => "def",
            Del => "del",
            DocCommentBlock => "#:",
            DocCommentTrailing => "trailing #: ",
            Dot => ".",
            Elif => "elif",
            Ellipsis => "...",
            Else => "else",
            Eof => "EOF",
            Equals => "=",
            EqualsEquals => "==",
            Except => "except",
            Finally => "finally",
            Float => "float literal",
            For => "for",
            From => "from",
            Global => "global",
            Greater => ">",
            GreaterEquals => ">=",
            GreaterGreater => ">>",
            GreaterGreaterEquals => ">>=",
            Identifier => "identifier",
            If => "if",
            Illegal => "illegal character",
            Import => "import",
            In => "in",
            Indent => "indent",
            Int => "integer literal",
            Is => "is",
            Isinstance => "isinstance",
            Lambda => "lambda",
            Lbrace => "{",
            Lbracket => "[",
            Less => "<",
            LessEquals => "<=",
            LessLess => "<<",
            LessLessEquals => "<<=",
            Load => "load",
            Lparen => "(",
            Minus => "-",
            MinusEquals => "-=",
            Newline => "newline",
            Nonlocal => "nonlocal",
            Not => "not",
            NotEquals => "!=",
            NotIn => "not in",
            Or => "or",
            Outdent => "outdent",
            Pass => "pass",
            Percent => "%",
            PercentEquals => "%=",
            Pipe => "|",
            PipeEquals => "|=",
            Plus => "+",
            PlusEquals => "+=",
            Raise => "raise",
            Rarrow => "->",
            Rbrace => "}",
            Rbracket => "]",
            Return => "return",
            Rparen => ")",
            Semi => ";",
            Slash => "/",
            SlashEquals => "/=",
            SlashSlash => "//",
            SlashSlashEquals => "//=",
            Star => "*",
            StarEquals => "*=",
            StarStar => "**",
            String => "string literal",
            Tilde => "~",
            Try => "try",
            While => "while",
            With => "with",
            Yield => "yield",
        }
    }

    fn keyword(word: &str) -> Option<Tok> {
        use Tok::*;
        Some(match word {
            "and" => And,
            "as" => As,
            "assert" => Assert,
            "break" => Break,
            "class" => Class,
            "continue" => Continue,
            "def" => Def,
            "del" => Del,
            "elif" => Elif,
            "else" => Else,
            "except" => Except,
            "finally" => Finally,
            "for" => For,
            "from" => From,
            "global" => Global,
            "if" => If,
            "import" => Import,
            "in" => In,
            "is" => Is,
            "lambda" => Lambda,
            "load" => Load,
            "nonlocal" => Nonlocal,
            "not" => Not,
            "or" => Or,
            "pass" => Pass,
            "raise" => Raise,
            "return" => Return,
            "try" => Try,
            "while" => While,
            "with" => With,
            "yield" => Yield,
            _ => return None,
        })
    }

    /// Lexer.EQUAL_TOKENS: `c=`.
    fn with_equals(c: char) -> Option<Tok> {
        use Tok::*;
        Some(match c {
            '=' => EqualsEquals,
            '!' => NotEquals,
            '>' => GreaterEquals,
            '<' => LessEquals,
            '+' => PlusEquals,
            '-' => MinusEquals,
            '*' => StarEquals,
            '/' => SlashEquals,
            '%' => PercentEquals,
            '^' => CaretEquals,
            '&' => AmpersandEquals,
            '|' => PipeEquals,
            _ => return None,
        })
    }
}

/// The value of a STRING, INT, FLOAT, IDENTIFIER or ILLEGAL token, as
/// Parser.tokenString prints it.
#[derive(Clone, Debug)]
enum Value {
    None,
    Text(String),
}

struct Lexer {
    buffer: Vec<char>,
    pos: usize,
    kind: Option<Tok>,
    start: usize,
    end: usize,
    value: Value,
    errors: Vec<(usize, String)>,
    indent_stack: Vec<usize>,
    open_parens: usize,
    check_indentation: bool,
    dents: i64,
    line_only_whitespace_or_comments: bool,
    /// FileOptions.allowTypeSyntax: `cast` and `isinstance` are keywords.
    type_syntax: bool,
    /// The buffer's line starts (FileLocations), computed once.
    locations: Locations,
}

impl Lexer {
    fn new(buffer: Vec<char>, type_syntax: bool) -> Self {
        Self {
            locations: Locations::new(&buffer),
            buffer,
            pos: 0,
            kind: None,
            start: 0,
            end: 0,
            value: Value::None,
            errors: Vec::new(),
            indent_stack: vec![0],
            open_parens: 0,
            check_indentation: true,
            dents: 0,
            line_only_whitespace_or_comments: true,
            type_syntax,
        }
    }

    fn kind(&self) -> Tok {
        self.kind.unwrap_or(Tok::Eof)
    }

    fn next_token(&mut self) {
        let after_newline = matches!(self.kind, Some(Tok::Newline | Tok::DocCommentBlock));
        self.tokenize();
        // Always end with a NEWLINE (or DOC_COMMENT_BLOCK) token.
        if self.kind == Some(Tok::Eof) && !after_newline {
            self.kind = Some(Tok::Newline);
        }
        if !matches!(
            self.kind,
            Some(
                Tok::Newline
                    | Tok::Indent
                    | Tok::Outdent
                    | Tok::DocCommentBlock
                    | Tok::DocCommentTrailing
            )
        ) {
            self.line_only_whitespace_or_comments = false;
        }
    }

    fn pop_paren(&mut self) {
        if self.open_parens == 0 {
            self.error("indentation error", self.pos - 1);
        } else {
            self.open_parens -= 1;
        }
    }

    fn error(&mut self, message: &str, pos: usize) {
        self.errors.push((pos, message.to_owned()));
    }

    fn set_token(&mut self, kind: Tok, start: usize, end: usize) {
        self.kind = Some(kind);
        self.start = start;
        self.end = end;
        self.value = Value::None;
    }

    fn set_value(&mut self, value: String) {
        self.value = Value::Text(value);
    }

    fn slice(&self, start: usize, end: usize) -> String {
        self.buffer[start..end].iter().collect()
    }

    fn newline(&mut self) {
        self.line_only_whitespace_or_comments = true;
        if self.open_parens > 0 {
            // In an expression: ignore space.
            while self.pos < self.buffer.len() {
                match self.buffer[self.pos] {
                    ' ' | '\t' | '\r' => self.pos += 1,
                    _ => return,
                }
            }
        } else {
            self.check_indentation = true;
            self.set_token(Tok::Newline, self.pos - 1, self.pos);
        }
    }

    fn compute_indentation(&mut self) {
        let mut indent = 0usize;
        while self.pos < self.buffer.len() {
            let c = self.buffer[self.pos];
            if c == ' ' {
                indent += 1;
                self.pos += 1;
            } else if c == '\r' {
                self.pos += 1;
            } else if c == '\t' {
                indent += 1;
                self.pos += 1;
                self.error(
                    "Tab characters are not allowed for indentation. Use spaces instead.",
                    self.pos,
                );
            } else if c == '\n' {
                indent = 0;
                self.pos += 1;
            } else if c == '#' {
                if self.peek(1) == Some(':') && self.open_parens == 0 {
                    // A doc comment: the caller emits its token.
                    return;
                }
                self.scan_to_newline();
                indent = 0;
            } else {
                break;
            }
        }
        if self.pos == self.buffer.len() {
            indent = 0;
        }
        let mut peeked = *self.indent_stack.last().unwrap_or(&0);
        if peeked < indent {
            self.indent_stack.push(indent);
            self.dents += 1;
        } else if peeked > indent {
            while peeked > indent {
                self.indent_stack.pop();
                self.dents -= 1;
                peeked = *self.indent_stack.last().unwrap_or(&0);
            }
            if peeked < indent {
                self.error("indentation error", self.pos - 1);
            }
        }
    }

    fn skip_triple_quote(&mut self, quote: char) -> bool {
        if self.peek(0) == Some(quote) && self.peek(1) == Some(quote) {
            self.pos += 2;
            true
        } else {
            false
        }
    }

    fn escaped_string_literal(&mut self, quote: char, raw: bool) {
        let literal_start = if raw { self.pos - 2 } else { self.pos - 1 };
        let triple = self.skip_triple_quote(quote);
        let mut literal = String::new();
        while self.pos < self.buffer.len() {
            let c = self.buffer[self.pos];
            self.pos += 1;
            match c {
                '\n' => {
                    if triple {
                        literal.push(c);
                    } else {
                        self.error("unclosed string literal", literal_start);
                        self.set_token(Tok::String, literal_start, self.pos);
                        self.set_value(literal);
                        return;
                    }
                }
                '\\' => {
                    if self.pos == self.buffer.len() {
                        self.error("unclosed string literal", literal_start);
                        self.set_token(Tok::String, literal_start, self.pos);
                        self.set_value(literal);
                        return;
                    }
                    if raw {
                        literal.push('\\');
                        if self.peek(0) == Some('\r') && self.peek(1) == Some('\n') {
                            literal.push('\n');
                            self.pos += 2;
                        } else if matches!(self.buffer[self.pos], '\r' | '\n') {
                            literal.push('\n');
                            self.pos += 1;
                        } else {
                            literal.push(self.buffer[self.pos]);
                            self.pos += 1;
                        }
                        continue;
                    }
                    let c = self.buffer[self.pos];
                    self.pos += 1;
                    match c {
                        '\r' => {
                            if self.peek(0) == Some('\n') {
                                self.pos += 1;
                            }
                        }
                        '\n' => {}
                        'a' => literal.push('\u{7}'),
                        'b' => literal.push('\u{8}'),
                        'f' => literal.push('\u{c}'),
                        'n' => literal.push('\n'),
                        'r' => literal.push('\r'),
                        't' => literal.push('\t'),
                        'v' => literal.push('\u{b}'),
                        '\\' => literal.push('\\'),
                        '\'' => literal.push('\''),
                        '"' => literal.push('"'),
                        '0'..='7' => {
                            let mut octal = c as u32 - '0' as u32;
                            if self.pos < self.buffer.len() {
                                let d = self.buffer[self.pos];
                                if ('0'..='7').contains(&d) {
                                    self.pos += 1;
                                    octal = (octal << 3) | (d as u32 - '0' as u32);
                                    if self.pos < self.buffer.len() {
                                        let d = self.buffer[self.pos];
                                        if ('0'..='7').contains(&d) {
                                            self.pos += 1;
                                            octal = (octal << 3) | (d as u32 - '0' as u32);
                                        }
                                    }
                                }
                            }
                            if octal > 0xff {
                                self.error(
                                    "octal escape sequence out of range (maximum is \\377)",
                                    self.pos - 1,
                                );
                            }
                            literal.push(char::from_u32(octal & 0xff).unwrap_or('\0'));
                        }
                        _ => {
                            self.error(
                                &format!(
                                    "invalid escape sequence: \\{c}. Use '\\\\' to insert '\\'."
                                ),
                                self.pos - 1,
                            );
                            literal.push('\\');
                            literal.push(c);
                        }
                    }
                }
                '\'' | '"' => {
                    if c != quote || (triple && !self.skip_triple_quote(quote)) {
                        literal.push(c);
                    } else {
                        self.set_token(Tok::String, literal_start, self.pos);
                        self.set_value(literal);
                        return;
                    }
                }
                _ => literal.push(c),
            }
        }
        self.error("unclosed string literal", literal_start);
        self.set_token(Tok::String, literal_start, self.pos);
        self.set_value(literal);
    }

    fn string_literal(&mut self, quote: char, raw: bool) {
        let literal_start = if raw { self.pos - 2 } else { self.pos - 1 };
        let content_start = self.pos;
        if self.skip_triple_quote(quote) {
            self.pos -= 2;
            self.escaped_string_literal(quote, raw);
            return;
        }
        while self.pos < self.buffer.len() {
            let c = self.buffer[self.pos];
            self.pos += 1;
            match c {
                '\n' => {
                    self.error("unclosed string literal", literal_start);
                    self.set_token(Tok::String, literal_start, self.pos);
                    let value = self.slice(content_start, self.pos - 1);
                    self.set_value(value);
                    return;
                }
                '\\' => {
                    if raw {
                        if self.peek(0) == Some('\r') && self.peek(1) == Some('\n') {
                            self.pos = content_start;
                            self.escaped_string_literal(quote, true);
                            return;
                        }
                        self.pos += 1;
                        continue;
                    }
                    self.pos = content_start;
                    self.escaped_string_literal(quote, false);
                    return;
                }
                '\'' | '"' if c == quote => {
                    self.set_token(Tok::String, literal_start, self.pos);
                    let value = self.slice(content_start, self.pos - 1);
                    self.set_value(value);
                    return;
                }
                _ => {}
            }
        }
        if self.pos > self.buffer.len() {
            self.pos = self.buffer.len();
        }
        self.error("unclosed string literal", literal_start);
        self.set_token(Tok::String, literal_start, self.pos);
        let value = self.slice(content_start, self.pos);
        self.set_value(value);
    }

    /// A doc comment (`#:`): a block of them or a trailing one.
    fn doc_comments(&mut self, first_start: usize, block: bool) {
        let mut last_end = self.pos;
        if block {
            let mut prev_line = self.locations.at(first_start).0;
            while self.peek(0) == Some('\n') {
                self.check_indentation = false;
                self.compute_indentation();
                if self.peek(0) != Some('#') || self.peek(1) != Some(':') {
                    break;
                }
                let line = self.locations.at(self.pos).0;
                if line != prev_line + 1 {
                    break;
                }
                prev_line = line;
                self.scan_to_newline();
                last_end = self.pos;
            }
            self.set_token(Tok::DocCommentBlock, first_start, last_end);
        } else {
            self.set_token(Tok::DocCommentTrailing, first_start, last_end);
        }
    }

    fn scan_to_newline(&mut self) {
        while self.pos < self.buffer.len() && self.buffer[self.pos] != '\n' {
            self.pos += 1;
        }
    }

    fn identifier_or_keyword(&mut self) {
        let old = self.pos - 1;
        while self.pos < self.buffer.len()
            && (self.buffer[self.pos].is_ascii_alphanumeric() || self.buffer[self.pos] == '_')
        {
            self.pos += 1;
        }
        let id = self.slice(old, self.pos);
        let keyword = Tok::keyword(&id).or(match id.as_str() {
            "cast" if self.type_syntax => Some(Tok::Cast),
            "isinstance" if self.type_syntax => Some(Tok::Isinstance),
            _ => None,
        });
        match keyword {
            Some(kind) => self.set_token(kind, old, self.pos),
            None => {
                self.set_token(Tok::Identifier, old, self.pos);
                self.set_value(id);
            }
        }
    }

    fn tokenize_two_chars(&mut self) -> bool {
        if self.pos + 2 >= self.buffer.len() {
            return false;
        }
        let (c1, c2) = (self.buffer[self.pos], self.buffer[self.pos + 1]);
        let kind = if c2 == '=' {
            Tok::with_equals(c1)
        } else if c1 == '*' && c2 == '*' {
            Some(Tok::StarStar)
        } else {
            None
        };
        match kind {
            Some(kind) => {
                self.set_token(kind, self.pos, self.pos + 2);
                true
            }
            None => false,
        }
    }

    fn peek(&self, i: usize) -> Option<char> {
        self.buffer.get(self.pos + i).copied()
    }

    fn next(&mut self) -> Option<char> {
        self.pos += 1;
        self.peek(0)
    }

    fn tokenize(&mut self) {
        if self.check_indentation {
            self.check_indentation = false;
            self.compute_indentation();
        }
        if self.dents != 0 {
            if self.dents < 0 {
                self.dents += 1;
                self.set_token(Tok::Outdent, self.pos.saturating_sub(1), self.pos);
            } else {
                self.dents -= 1;
                self.set_token(Tok::Indent, self.pos.saturating_sub(1), self.pos);
            }
            return;
        }
        self.kind = None;
        while self.pos < self.buffer.len() {
            if self.tokenize_two_chars() {
                self.pos += 2;
                return;
            }
            let c = self.buffer[self.pos];
            self.pos += 1;
            let at = self.pos - 1;
            match c {
                '{' => {
                    self.set_token(Tok::Lbrace, at, self.pos);
                    self.open_parens += 1;
                }
                '}' => {
                    self.set_token(Tok::Rbrace, at, self.pos);
                    self.pop_paren();
                }
                '(' => {
                    self.set_token(Tok::Lparen, at, self.pos);
                    self.open_parens += 1;
                }
                ')' => {
                    self.set_token(Tok::Rparen, at, self.pos);
                    self.pop_paren();
                }
                '[' => {
                    self.set_token(Tok::Lbracket, at, self.pos);
                    self.open_parens += 1;
                }
                ']' => {
                    self.set_token(Tok::Rbracket, at, self.pos);
                    self.pop_paren();
                }
                '>' => {
                    if self.peek(0) == Some('>') && self.peek(1) == Some('=') {
                        self.set_token(Tok::GreaterGreaterEquals, at, self.pos + 2);
                        self.pos += 2;
                    } else if self.peek(0) == Some('>') {
                        self.set_token(Tok::GreaterGreater, at, self.pos + 1);
                        self.pos += 1;
                    } else {
                        self.set_token(Tok::Greater, at, self.pos);
                    }
                }
                '<' => {
                    if self.peek(0) == Some('<') && self.peek(1) == Some('=') {
                        self.set_token(Tok::LessLessEquals, at, self.pos + 2);
                        self.pos += 2;
                    } else if self.peek(0) == Some('<') {
                        self.set_token(Tok::LessLess, at, self.pos + 1);
                        self.pos += 1;
                    } else {
                        self.set_token(Tok::Less, at, self.pos);
                    }
                }
                ':' => self.set_token(Tok::Colon, at, self.pos),
                ',' => self.set_token(Tok::Comma, at, self.pos),
                '+' => self.set_token(Tok::Plus, at, self.pos),
                '-' => {
                    if self.peek(0) == Some('>') {
                        self.set_token(Tok::Rarrow, at, self.pos + 1);
                        self.pos += 1;
                    } else {
                        self.set_token(Tok::Minus, at, self.pos);
                    }
                }
                '|' => self.set_token(Tok::Pipe, at, self.pos),
                '=' => self.set_token(Tok::Equals, at, self.pos),
                '%' => self.set_token(Tok::Percent, at, self.pos),
                '~' => self.set_token(Tok::Tilde, at, self.pos),
                '&' => self.set_token(Tok::Ampersand, at, self.pos),
                '^' => self.set_token(Tok::Caret, at, self.pos),
                '/' => {
                    if self.peek(0) == Some('/') && self.peek(1) == Some('=') {
                        self.set_token(Tok::SlashSlashEquals, at, self.pos + 2);
                        self.pos += 2;
                    } else if self.peek(0) == Some('/') {
                        self.set_token(Tok::SlashSlash, at, self.pos + 1);
                        self.pos += 1;
                    } else {
                        self.set_token(Tok::Slash, at, self.pos);
                    }
                }
                ';' => self.set_token(Tok::Semi, at, self.pos),
                '*' => self.set_token(Tok::Star, at, self.pos),
                ' ' | '\t' | '\r' => {}
                '\\' => {
                    if self.peek(0) == Some('\n') {
                        self.pos += 1;
                    } else if self.peek(0) == Some('\r') && self.peek(1) == Some('\n') {
                        self.pos += 2;
                    } else {
                        self.set_token(Tok::Illegal, at, self.pos);
                        self.set_value(c.to_string());
                    }
                }
                '\n' => self.newline(),
                '#' => {
                    let old = at;
                    self.scan_to_newline();
                    let doc = self.buffer.get(old + 1) == Some(&':');
                    if doc && self.open_parens == 0 {
                        let block = self.line_only_whitespace_or_comments;
                        self.doc_comments(old, block);
                    }
                }
                '\'' | '"' => self.string_literal(c, false),
                _ => {
                    if c == 'r' && matches!(self.peek(0), Some('\'' | '"')) {
                        let quote = self.peek(0).unwrap_or('"');
                        self.pos += 1;
                        self.string_literal(quote, true);
                    } else if c == '.' || c.is_ascii_digit() {
                        self.pos -= 1;
                        self.scan_number_or_dot_or_ellipsis(c);
                    } else if c.is_ascii_alphabetic() || c == '_' {
                        self.identifier_or_keyword();
                    } else {
                        self.error(&format!("invalid character: '{c}'"), at);
                    }
                }
            }
            if self.kind.is_some() {
                return;
            }
        }
        if self.indent_stack.len() > 1 {
            self.set_token(Tok::Newline, self.pos.saturating_sub(1), self.pos);
            while self.indent_stack.len() > 1 {
                self.indent_stack.pop();
                self.dents -= 1;
            }
            return;
        }
        self.set_token(Tok::Eof, self.pos, self.pos);
    }

    fn scan_number_or_dot_or_ellipsis(&mut self, first: char) {
        let start = self.pos;
        let mut fraction = false;
        let mut exponent = false;
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
        let mut c = Some(first);
        if first == '.' {
            if !digit(self.peek(1)) {
                if self.peek(1) == Some('.') && self.peek(2) == Some('.') {
                    self.pos += 3;
                    self.set_token(Tok::Ellipsis, start, self.pos);
                } else {
                    self.pos += 1;
                    self.set_token(Tok::Dot, start, self.pos);
                }
                return;
            }
            fraction = true;
        } else if first == '0' {
            c = self.next();
            if c == Some('.') {
                fraction = true;
            } else if matches!(c, Some('x' | 'X')) {
                c = self.next();
                if !c.is_some_and(|c| c.is_ascii_hexdigit()) {
                    self.error("invalid hex literal", start);
                }
                while c.is_some_and(|c| c.is_ascii_hexdigit()) {
                    c = self.next();
                }
            } else if matches!(c, Some('o' | 'O')) {
                c = self.next();
                while digit(c) {
                    c = self.next();
                }
            } else if matches!(c, Some('b' | 'B')) {
                c = self.next();
                if !matches!(c, Some('0' | '1')) {
                    self.error("invalid binary literal", start);
                }
                while matches!(c, Some('0' | '1')) {
                    c = self.next();
                }
            } else {
                while digit(c) {
                    c = self.next();
                }
                if c == Some('.') {
                    fraction = true;
                } else if matches!(c, Some('e' | 'E')) {
                    exponent = true;
                }
            }
        } else {
            while digit(c) {
                c = self.next();
            }
            if c == Some('.') {
                fraction = true;
            } else if matches!(c, Some('e' | 'E')) {
                exponent = true;
            }
        }
        if fraction {
            c = self.next();
            while digit(c) {
                c = self.next();
            }
            if matches!(c, Some('e' | 'E')) {
                exponent = true;
            }
        }
        if exponent {
            c = self.next();
            if matches!(c, Some('+' | '-')) {
                c = self.next();
            }
            while digit(c) {
                c = self.next();
            }
        }
        let text = self.slice(start, self.pos);
        if fraction || exponent {
            self.set_token(Tok::Float, start, self.pos);
            let value = match text.parse::<f64>() {
                Ok(value) => {
                    if !value.is_finite() {
                        self.error("floating-point literal too large", start);
                    }
                    value
                }
                Err(_) => {
                    self.error("invalid float literal", start);
                    0.0
                }
            };
            self.set_value(java_double(value));
            return;
        }
        self.set_token(Tok::Int, start, self.pos);
        let value = match int_literal(&text) {
            Ok(value) => value,
            Err(message) => {
                self.error(&message, start);
                "0".to_owned()
            }
        };
        self.set_value(value);
    }
}

/// IntLiteral.scan's value as Number.toString, or its NumberFormatException
/// message.
fn int_literal(literal: &str) -> Result<String, String> {
    let mut digits = literal;
    let mut radix = 10;
    let bytes = literal.as_bytes();
    if bytes.len() > 1 && bytes[0] == b'0' {
        match bytes[1] {
            b'x' | b'X' => {
                radix = 16;
                digits = &literal[2..];
            }
            b'o' | b'O' => {
                radix = 8;
                digits = &literal[2..];
            }
            _ => {
                return Err(format!(
                    "invalid octal literal: {literal} (use '0o{}')",
                    &literal[1..]
                ));
            }
        }
    }
    match u128::from_str_radix(digits, radix) {
        Ok(value) => Ok(value.to_string()),
        Err(_) if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) => {
            // Wider than u128 (BigInteger): its digits as written.
            Ok(digits.to_owned())
        }
        Err(_) => Err(format!("invalid base-{radix} integer literal: {literal}")),
    }
}

/// Double.toString.
fn java_double(value: f64) -> String {
    let magnitude = value.abs();
    if value == 0.0 || (1e-3..1e7).contains(&magnitude) {
        let text = format!("{value}");
        if text.contains('.') || text.contains("inf") || text.contains("NaN") {
            text
        } else {
            format!("{text}.0")
        }
    } else {
        let text = format!("{value:e}");
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let mantissa = if mantissa.contains('.') {
            mantissa.to_owned()
        } else {
            format!("{mantissa}.0")
        };
        format!("{mantissa}E{exponent}")
    }
}

/// What the parser's callers read of an expression (its AST node's class)
/// and the misparsed expressions it holds.
#[derive(Clone, Debug, Default)]
struct Expr {
    kind: ExprKind,
    /// The `contains syntax errors` reports (indices in Facts::resolver)
    /// of the misparsed expressions in it: cancelled when the parser drops
    /// it, or when it is a binding.
    refs: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ExprKind {
    /// An Identifier (also Parser.makeErrorExpression's), with its name.
    Ident(String),
    /// A StringLiteral (a docstring statement; `"a" + "b"` folds into one).
    Str,
    /// A dict literal (DotBazelFileSyntaxChecker: `**{...}`).
    Dict,
    #[default]
    Other,
}

impl Expr {
    fn other() -> Self {
        Self::default()
    }

    /// An Identifier's name (a binding's).
    fn ident_name(self) -> String {
        match self.kind {
            ExprKind::Ident(name) => name,
            _ => String::new(),
        }
    }

    fn of(kind: ExprKind) -> Self {
        Self {
            kind,
            refs: Vec::new(),
        }
    }

    fn is_ident(&self) -> bool {
        matches!(self.kind, ExprKind::Ident(_))
    }

    /// An expression made of `self` and `other`: what both hold.
    fn with(mut self, other: Expr) -> Self {
        self.refs.extend(other.refs);
        self
    }

    fn into_other(self) -> Self {
        Self {
            kind: ExprKind::Other,
            refs: self.refs,
        }
    }
}

const STATEMENT_TERMINATORS: &[Tok] = &[Tok::Eof, Tok::Newline, Tok::DocCommentTrailing, Tok::Semi];
const LIST_TERMINATORS: &[Tok] = &[Tok::Eof, Tok::Rbracket, Tok::Semi];
const DICT_TERMINATORS: &[Tok] = &[Tok::Eof, Tok::Rbrace, Tok::Semi];
const EXPR_LIST_TERMINATORS: &[Tok] = &[
    Tok::Eof,
    Tok::Newline,
    Tok::DocCommentTrailing,
    Tok::Equals,
    Tok::Rbrace,
    Tok::Rbracket,
    Tok::Rparen,
    Tok::Semi,
];
const EXPR_TERMINATORS: &[Tok] = &[
    Tok::Colon,
    Tok::Comma,
    Tok::Eof,
    Tok::For,
    Tok::Minus,
    Tok::Percent,
    Tok::Plus,
    Tok::Rbracket,
    Tok::Rparen,
    Tok::Slash,
];

/// Parser.operatorPrecedence, lowest first.
const PRECEDENCE: &[&[Tok]] = &[
    &[Tok::Or],
    &[Tok::And],
    &[Tok::Not],
    &[
        Tok::EqualsEquals,
        Tok::NotEquals,
        Tok::Less,
        Tok::LessEquals,
        Tok::Greater,
        Tok::GreaterEquals,
        Tok::In,
        Tok::NotIn,
    ],
    &[Tok::Pipe],
    &[Tok::Caret],
    &[Tok::Ampersand],
    &[Tok::GreaterGreater, Tok::LessLess],
    &[Tok::Minus, Tok::Plus],
    &[Tok::Slash, Tok::SlashSlash, Tok::Star, Tok::Percent],
];

const AUGMENTED: &[Tok] = &[
    Tok::PlusEquals,
    Tok::MinusEquals,
    Tok::StarEquals,
    Tok::SlashEquals,
    Tok::SlashSlashEquals,
    Tok::PercentEquals,
    Tok::AmpersandEquals,
    Tok::CaretEquals,
    Tok::PipeEquals,
    Tok::GreaterGreaterEquals,
    Tok::LessLessEquals,
];

/// How deep the port's recursive productions (`parse_test`,
/// `parse_test_prec`, `parse_primary`, `parse_type_argument`,
/// `parse_suite`) may nest. Bazel has no limit: its parser runs until the
/// JVM stack overflows, and reports the StackOverflowError as an internal
/// error with a Java trace (Parser.java:1371-1390), which the port cannot
/// reproduce. Deeper input sets [`Parser::overflow`] and the port reports
/// nothing, so native's message stands. The limit keeps the port's stack
/// well inside the smallest thread that runs it (2 MiB: a Rust thread's
/// default, the test harness's; loading workers have 16 MiB), in debug
/// builds too (`deep_nesting_falls_back_to_native` measures it).
const MAX_DEPTH: usize = 500;

struct Parser {
    lexer: Lexer,
    facts: Facts,
    errors_count: usize,
    recovery: bool,
    inside_type_expr: bool,
    /// FileOptions.allowTypeSyntax (and tolerateInvalidTypeExpressions).
    type_syntax: bool,
    /// Function nesting (the Resolver's local blocks).
    function_depth: usize,
    /// `for` loops around the statement, in its function.
    loop_depth: usize,
    /// Suites around the statement (0: a file-level statement).
    block_depth: usize,
    /// DotBazelFileSyntaxChecker prunes below a def or lambda.
    pruned: usize,
    /// The recursive productions entered ([`MAX_DEPTH`]).
    depth: usize,
    /// The input nests deeper than [`MAX_DEPTH`]: the lexer is pinned at
    /// the end of the file and [`errors`] reports nothing.
    overflow: bool,
    /// The end of the last token consumed (an expression's end offset).
    previous_end: usize,
}

impl Parser {
    fn new(lexer: Lexer, type_syntax: bool) -> Self {
        let mut parser = Self {
            lexer,
            facts: Facts::default(),
            errors_count: 0,
            recovery: false,
            inside_type_expr: false,
            type_syntax,
            function_depth: 0,
            loop_depth: 0,
            block_depth: 0,
            pruned: 0,
            depth: 0,
            overflow: false,
            previous_end: 0,
        };
        parser.next_token();
        parser
    }

    fn kind(&self) -> Tok {
        self.lexer.kind()
    }

    /// Enter a recursive production: false (enter nothing) past
    /// [`MAX_DEPTH`], which ends the input ([`Parser::overflow`]).
    fn descend(&mut self) -> bool {
        if self.depth >= MAX_DEPTH {
            self.overflow = true;
        }
        if self.overflow {
            self.lexer.kind = Some(Tok::Eof);
            return false;
        }
        self.depth += 1;
        #[cfg(test)]
        tests::note_stack();
        true
    }

    fn ascend(&mut self) {
        self.depth -= 1;
    }

    fn token_string(kind: Tok, value: &Value) -> String {
        match (kind, value) {
            (Tok::String, Value::Text(text)) => format!("\"{text}\""),
            (Tok::String, Value::None) => "\"\"".to_owned(),
            (_, Value::Text(text)) => text.clone(),
            (_, Value::None) => kind.name().to_owned(),
        }
    }

    fn report_error(&mut self, offset: usize, message: String) {
        self.errors_count += 1;
        if self.errors_count <= 5 {
            self.lexer.errors.push((offset, message));
        }
    }

    fn syntax_error(&mut self, message: &str) {
        let (offset, kind, value) = (self.lexer.start, self.kind(), self.lexer.value.clone());
        self.syntax_error_at(offset, kind, &value, message);
    }

    fn syntax_error_at(&mut self, offset: usize, kind: Tok, value: &Value, message: &str) {
        if !self.recovery {
            if kind == Tok::Indent {
                self.report_error(offset, "indentation error".to_owned());
            } else {
                let token = Self::token_string(kind, value);
                self.report_error(offset, format!("syntax error at '{token}': {message}"));
            }
            self.recovery = true;
        }
    }

    fn expect(&mut self, kind: Tok) -> usize {
        if self.kind() != kind {
            self.syntax_error(&format!("expected {}", kind.name()));
        }
        self.next_token()
    }

    fn expect_and_recover(&mut self, kind: Tok) -> usize {
        if self.kind() != kind {
            self.syntax_error(&format!("expected {}", kind.name()));
        } else {
            self.recovery = false;
        }
        self.next_token()
    }

    fn sync_past(&mut self, terminators: &[Tok]) -> usize {
        while !terminators.contains(&self.kind()) {
            self.next_token();
        }
        let end = self.lexer.end;
        self.next_token();
        end
    }

    fn sync_to(&mut self, terminators: &[Tok]) -> usize {
        let mut previous = self.lexer.end;
        self.next_token();
        let mut current = previous;
        while !terminators.contains(&self.kind()) {
            self.next_token();
            previous = current;
            current = self.lexer.end;
        }
        previous
    }

    fn check_forbidden_keywords(&mut self) {
        let message = match self.kind() {
            Tok::Assert => "'assert' not supported, use 'fail' instead".to_owned(),
            Tok::Del => {
                "'del' not supported, use '.pop()' to delete an item from a dictionary or a list"
                    .to_owned()
            }
            Tok::Import => "'import' not supported, use 'load' instead".to_owned(),
            Tok::Is => "'is' not supported, use '==' instead".to_owned(),
            Tok::Raise => "'raise' not supported, use 'fail' instead".to_owned(),
            Tok::Try => "'try' not supported, all exceptions are fatal".to_owned(),
            Tok::While => "'while' not supported, use 'for' instead".to_owned(),
            kind @ (Tok::As
            | Tok::Class
            | Tok::Except
            | Tok::Finally
            | Tok::From
            | Tok::Global
            | Tok::Nonlocal
            | Tok::With
            | Tok::Yield) => format!("keyword '{}' not supported", kind.name()),
            _ => return,
        };
        let offset = self.lexer.start;
        self.report_error(offset, message);
    }

    fn next_token(&mut self) -> usize {
        let previous = self.lexer.start;
        self.previous_end = self.lexer.end;
        if self.lexer.kind != Some(Tok::Eof) {
            self.lexer.next_token();
        }
        self.check_forbidden_keywords();
        previous
    }

    /// The Resolver reports `message` at `offset` (in its visitor order:
    /// the parser's, for what this port records).
    fn resolver_error(&mut self, offset: usize, message: String) -> usize {
        self.facts.resolver.push(Some((offset, message)));
        self.facts.resolver.len() - 1
    }

    /// Parser.makeErrorExpression: an Identifier of the misparsed text,
    /// which the Resolver reports when it resolves it (`contains syntax
    /// errors`; a type expression is not resolved). `dropped`: what the
    /// parser discards in its place.
    fn error_expression(&mut self, start: usize, end: usize, dropped: Vec<Expr>) -> Expr {
        for expr in dropped {
            self.drop_expr(expr);
        }
        let name = self.lexer.slice(start, end.max(start));
        let mut expr = Expr::of(ExprKind::Ident(name.clone()));
        if !self.inside_type_expr && !is_valid_identifier(&name) {
            let index = self.resolver_error(start, "contains syntax errors".to_owned());
            expr.refs.push(index);
        }
        expr
    }

    /// The parser discards `expr` (not in the syntax tree the Resolver
    /// visits).
    fn drop_expr(&mut self, expr: Expr) {
        for index in expr.refs {
            self.facts.resolver[index] = None;
        }
    }

    /// `expr` is a binding (an assignment's or loop's identifier, a
    /// keyword argument's name): its misparsed text is not resolved.
    fn bind(&mut self, expr: &mut Expr) {
        if expr.is_ident() {
            for index in std::mem::take(&mut expr.refs) {
                self.facts.resolver[index] = None;
            }
        }
    }

    fn check(&mut self, offset: usize, check: BuildCheck) {
        if self.pruned == 0 {
            self.facts.build_checks.push((offset, check));
        }
    }

    fn top_level(&self) -> bool {
        self.function_depth == 0
    }

    // --- statements ---

    fn parse_file_input(&mut self) {
        while self.kind() != Tok::Eof {
            if self.kind() == Tok::Newline {
                self.expect_and_recover(Tok::Newline);
            } else if self.recovery {
                self.sync_to(STATEMENT_TERMINATORS);
                self.recovery = false;
            } else {
                self.maybe_parse_doc_comment_block();
                if self.kind() == Tok::Eof {
                    break;
                }
                self.parse_statement();
            }
        }
    }

    fn maybe_parse_doc_comment_block(&mut self) {
        while self.kind() == Tok::DocCommentBlock {
            self.next_token();
        }
    }

    fn parse_statement(&mut self) {
        let start = self.lexer.start;
        let compound = match self.kind() {
            Tok::Def => {
                self.parse_def_statement();
                true
            }
            Tok::If => {
                self.parse_if_statement();
                true
            }
            Tok::For => {
                self.parse_for_statement();
                true
            }
            _ => {
                self.parse_simple_statement();
                false
            }
        };
        if compound && self.block_depth == 0 && self.top_level() {
            self.facts.statements.push((start, StatementKind::Other));
        }
    }

    fn parse_simple_statement(&mut self) {
        self.parse_small_statement_recorded();
        while self.kind() == Tok::Semi {
            self.next_token();
            if matches!(self.kind(), Tok::Newline | Tok::DocCommentTrailing) {
                break;
            }
            self.parse_small_statement_recorded();
        }
        if self.kind() == Tok::DocCommentTrailing {
            self.next_token();
        }
        self.expect_and_recover(Tok::Newline);
    }

    fn parse_small_statement_recorded(&mut self) {
        let start = self.lexer.start;
        let kind = self.parse_small_statement();
        if self.block_depth == 0 && self.top_level() {
            self.facts.statements.push((start, kind));
        }
    }

    fn parse_small_statement(&mut self) -> StatementKind {
        let start = self.lexer.start;
        match self.kind() {
            Tok::Return => {
                if self.top_level() {
                    self.resolver_error(
                        start,
                        "return statements must be inside a function".to_owned(),
                    );
                }
                self.expect(Tok::Return);
                if !STATEMENT_TERMINATORS.contains(&self.kind()) {
                    self.parse_expr();
                }
                return StatementKind::Other;
            }
            Tok::Break | Tok::Continue => {
                if self.loop_depth == 0 {
                    let kind = self.kind().name();
                    self.resolver_error(
                        start,
                        format!("{kind} statement must be inside a for loop"),
                    );
                }
                self.next_token();
                return StatementKind::Other;
            }
            Tok::Pass => {
                self.next_token();
                return StatementKind::Other;
            }
            Tok::Load => {
                if !self.top_level() {
                    self.resolver_error(start, "load statement not at top level".to_owned());
                }
                self.parse_load_statement();
                return StatementKind::Load;
            }
            _ => {}
        }
        let mut lhs = self.parse_expr();
        // Type alias: the soft keyword `type` before an identifier.
        if self.kind() == Tok::Identifier && lhs.kind == ExprKind::Ident("type".to_owned()) {
            self.drop_expr(lhs);
            if self.check_allow_type_syntax(start, Tok::Identifier, &Value::Text("type".to_owned()))
                && !self.top_level()
            {
                self.resolver_error(start, "type alias statement not at top level".to_owned());
            }
            self.parse_ident();
            self.parse_optional_type_parameters();
            self.expect(Tok::Equals);
            self.parse_type_expr_with_fallback();
            return StatementKind::Other;
        }
        let colon_offset = self.lexer.start;
        let typed = self.maybe_parse_type_annotation_after(Tok::Colon);
        let augmented = AUGMENTED.contains(&self.kind());
        if self.kind() == Tok::Equals || augmented {
            self.next_token();
            let rhs = self.parse_expr();
            // (The Resolver visits the right-hand side first.)
            let _ = rhs;
            if self.kind() == Tok::DocCommentTrailing {
                self.next_token();
            }
            if !augmented {
                self.bind(&mut lhs);
            }
            if typed.is_some() {
                if !lhs.is_ident() {
                    self.syntax_error_at(
                        colon_offset,
                        Tok::Colon,
                        &Value::None,
                        "type annotations must have a single identifier on the left-hand side",
                    );
                }
                if augmented {
                    self.syntax_error_at(
                        colon_offset,
                        Tok::Colon,
                        &Value::None,
                        "type annotations not allowed on augmented assignment statements",
                    );
                }
            }
            StatementKind::Other
        } else if let Some(type_expr) = typed {
            if self.kind() == Tok::DocCommentTrailing {
                self.next_token();
            }
            if !lhs.is_ident() {
                self.syntax_error_at(
                    colon_offset,
                    Tok::Colon,
                    &Value::None,
                    "type annotations must have a single identifier on the left-hand side",
                );
                // An expression statement of the misparsed text from the
                // left-hand side to the type's end.
                let end = self.previous_end.max(start);
                self.error_expression(start, end, vec![lhs, type_expr]);
                return StatementKind::Other;
            }
            // A var statement: the identifier is a binding.
            self.bind(&mut lhs);
            self.drop_expr(type_expr);
            StatementKind::Other
        } else if lhs.kind == ExprKind::Str {
            StatementKind::Docstring
        } else {
            StatementKind::Other
        }
    }

    fn parse_load_statement(&mut self) {
        self.expect(Tok::Load);
        self.expect(Tok::Lparen);
        if self.kind() != Tok::String {
            self.expect(Tok::String);
            return;
        }
        self.parse_string_literal();
        if self.kind() == Tok::Rparen {
            self.syntax_error("expected at least one symbol to load");
            return;
        }
        self.expect(Tok::Comma);
        self.parse_load_symbol();
        while self.kind() != Tok::Rparen && self.kind() != Tok::Eof {
            self.expect(Tok::Comma);
            if self.kind() == Tok::Rparen {
                break;
            }
            self.parse_load_symbol();
        }
        self.expect(Tok::Rparen);
    }

    fn parse_load_symbol(&mut self) {
        if self.kind() != Tok::String && self.kind() != Tok::Identifier {
            self.syntax_error("expected either a literal string or an identifier");
            return;
        }
        if self.kind() == Tok::Identifier {
            self.expect(Tok::Identifier);
            self.expect(Tok::Equals);
            if self.kind() != Tok::String {
                self.syntax_error("expected string");
                return;
            }
        }
        self.next_token();
    }

    fn parse_if_statement(&mut self) {
        let offset = self.expect(Tok::If);
        self.check(offset, BuildCheck::If);
        if self.top_level() {
            self.resolver_error(offset, "if statements are not allowed at the top level. You may move it inside a function or use an if expression (x if condition else y).".to_owned());
        }
        self.parse_test();
        self.expect(Tok::Colon);
        self.parse_suite();
        while self.kind() == Tok::Elif {
            // An elif is the else block's IfStatement (visited too).
            let offset = self.expect(Tok::Elif);
            self.check(offset, BuildCheck::If);
            if self.top_level() {
                self.resolver_error(offset, "if statements are not allowed at the top level. You may move it inside a function or use an if expression (x if condition else y).".to_owned());
            }
            self.parse_test();
            self.expect(Tok::Colon);
            self.parse_suite();
        }
        if self.kind() == Tok::Else {
            self.expect(Tok::Else);
            self.expect(Tok::Colon);
            self.parse_suite();
        }
    }

    fn parse_for_statement(&mut self) {
        let offset = self.expect(Tok::For);
        self.check(offset, BuildCheck::For);
        if self.top_level() {
            self.resolver_error(offset, "for loops are not allowed at the top level. You may move it inside a function or use a comprehension, [f(x) for x in sequence]".to_owned());
        }
        let mut variables = self.parse_for_loop_variables();
        self.expect(Tok::In);
        self.parse_expr();
        for variable in &mut variables {
            self.bind(variable);
        }
        self.expect(Tok::Colon);
        self.loop_depth += 1;
        self.parse_suite();
        self.loop_depth -= 1;
    }

    fn parse_def_statement(&mut self) {
        let offset = self.expect(Tok::Def);
        self.check(offset, BuildCheck::Def);
        self.pruned += 1;
        self.parse_ident();
        self.parse_optional_type_parameters();
        self.expect(Tok::Lparen);
        let parameters = self.parse_parameters(true);
        self.expect(Tok::Rparen);
        if let Some(returned) = self.maybe_parse_type_annotation_after(Tok::Rarrow) {
            self.drop_expr(returned);
        }
        // (The Resolver checks the parameters after the defaults and the
        // return type.)
        self.check_parameters(parameters);
        self.expect(Tok::Colon);
        let loops = std::mem::take(&mut self.loop_depth);
        self.function_depth += 1;
        self.parse_suite();
        self.function_depth -= 1;
        self.loop_depth = loops;
        self.pruned -= 1;
    }

    fn parse_parameters(&mut self, def_statement: bool) -> Vec<Parameter> {
        let mut parameters = Vec::new();
        while !matches!(self.kind(), Tok::Rparen | Tok::Colon | Tok::Eof) {
            if !parameters.is_empty() {
                self.expect(Tok::Comma);
                if self.kind() == Tok::Rparen {
                    break;
                }
            }
            parameters.push(self.parse_parameter(def_statement));
        }
        parameters
    }

    fn parse_parameter(&mut self, def_statement: bool) -> Parameter {
        if self.kind() == Tok::StarStar {
            let offset = self.next_token();
            let name = self.parse_ident().ident_name();
            if def_statement && let Some(expr) = self.maybe_parse_type_annotation_after(Tok::Colon)
            {
                self.drop_expr(expr);
            }
            return Parameter::StarStar(offset, name);
        }
        if self.kind() == Tok::Star {
            let offset = self.next_token();
            if self.kind() == Tok::Identifier {
                let name = self.parse_ident().ident_name();
                if def_statement
                    && let Some(expr) = self.maybe_parse_type_annotation_after(Tok::Colon)
                {
                    self.drop_expr(expr);
                }
                return Parameter::Star(offset, Some(name));
            }
            return Parameter::Star(offset, None);
        }
        let offset = self.lexer.start;
        let name = self.parse_ident().ident_name();
        if def_statement && let Some(expr) = self.maybe_parse_type_annotation_after(Tok::Colon) {
            self.drop_expr(expr);
        }
        if self.kind() == Tok::Equals {
            self.next_token();
            self.parse_test();
            return Parameter::Optional(offset, name);
        }
        Parameter::Mandatory(offset, name)
    }

    /// Resolver.resolveFunction's checks of the parameters' order and
    /// names (bindParam's `duplicate parameter`).
    fn check_parameters(&mut self, parameters: Vec<Parameter>) {
        let mut star: Option<(usize, Option<String>)> = None;
        let mut star_star: Option<(usize, String)> = None;
        let mut seen_optional = false;
        let mut keyword_only = 0;
        let mut bound = std::collections::HashSet::new();
        let mut bind = |parser: &mut Self, offset: usize, name: String| {
            if !bound.insert(name.clone()) {
                parser.resolver_error(offset, format!("duplicate parameter: {name}"));
            }
        };
        for parameter in parameters {
            match parameter {
                Parameter::Mandatory(offset, name) => {
                    if let Some((_, kwargs)) = &star_star {
                        let message =
                            format!("required parameter {name} may not follow **{kwargs}");
                        self.resolver_error(offset, message);
                    } else if star.is_some() {
                        keyword_only += 1;
                    } else if seen_optional {
                        let message = format!(
                            "required positional parameter {name} may not follow an optional parameter"
                        );
                        self.resolver_error(offset, message);
                    }
                    bind(self, offset, name);
                }
                Parameter::Optional(offset, name) => {
                    seen_optional = true;
                    if let Some((_, kwargs)) = &star_star {
                        let message = format!("optional parameter may not follow **{kwargs}");
                        self.resolver_error(offset, message);
                    } else if star.is_some() {
                        keyword_only += 1;
                    }
                    bind(self, offset, name);
                }
                Parameter::Star(offset, name) => {
                    if let Some((_, kwargs)) = &star_star {
                        let message = format!("* parameter may not follow **{kwargs}");
                        self.resolver_error(offset, message);
                    } else if star.is_some() {
                        self.resolver_error(offset, "multiple * parameters not allowed".to_owned());
                    } else {
                        star = Some((offset, name));
                    }
                }
                Parameter::StarStar(offset, name) => {
                    if star_star.is_some() {
                        self.resolver_error(
                            offset,
                            "multiple ** parameters not allowed".to_owned(),
                        );
                    }
                    star_star = Some((offset, name));
                }
            }
        }
        match star {
            Some((offset, Some(name))) => bind(self, offset, name),
            Some((offset, None)) if keyword_only == 0 => {
                let message = "bare * must be followed by keyword-only parameters".to_owned();
                self.resolver_error(offset, message);
            }
            _ => {}
        }
        if let Some((offset, name)) = star_star {
            bind(self, offset, name);
        }
    }

    fn parse_suite(&mut self) {
        if self.descend() {
            self.parse_suite_inner();
            self.ascend();
        }
    }

    fn parse_suite_inner(&mut self) {
        self.block_depth += 1;
        if self.kind() == Tok::DocCommentTrailing {
            self.next_token();
        }
        if self.kind() == Tok::Newline {
            self.expect(Tok::Newline);
            self.maybe_parse_doc_comment_block();
            if self.kind() != Tok::Indent {
                let offset = self.lexer.start;
                self.report_error(offset, "expected an indented block".to_owned());
                self.block_depth -= 1;
                return;
            }
            self.expect(Tok::Indent);
            while self.kind() != Tok::Outdent && self.kind() != Tok::Eof {
                self.parse_statement();
                self.maybe_parse_doc_comment_block();
            }
            self.expect_and_recover(Tok::Outdent);
        } else {
            self.parse_simple_statement();
        }
        self.block_depth -= 1;
    }

    // --- expressions ---

    fn parse_expr(&mut self) -> Expr {
        let expr = self.parse_test();
        if self.kind() != Tok::Comma {
            return expr;
        }
        let rest = self.parse_expr_list(false);
        expr.with(rest).into_other()
    }

    fn parse_expr_list(&mut self, trailing_comma_allowed: bool) -> Expr {
        let mut all = Expr::other();
        while self.kind() == Tok::Comma {
            self.expect(Tok::Comma);
            if EXPR_LIST_TERMINATORS.contains(&self.kind()) {
                if !trailing_comma_allowed {
                    let offset = self.lexer.start;
                    self.report_error(
                        offset,
                        "Trailing comma is allowed only in parenthesized tuples.".to_owned(),
                    );
                }
                break;
            }
            let element = self.parse_test();
            all = all.with(element);
        }
        all
    }

    fn parse_test(&mut self) -> Expr {
        if !self.descend() {
            return Expr::other();
        }
        let expr = self.parse_test_inner();
        self.ascend();
        expr
    }

    fn parse_test_inner(&mut self) -> Expr {
        let start = self.lexer.start;
        if self.kind() == Tok::Lambda {
            return self.parse_lambda(true);
        }
        let expr = self.parse_test_prec(0);
        if self.kind() == Tok::If {
            self.next_token();
            let condition = self.parse_test_prec(0);
            if self.kind() == Tok::Else {
                self.next_token();
                let other = self.parse_test();
                return expr.with(condition).with(other).into_other();
            }
            self.report_error(
                start,
                "missing else clause in conditional expression or semicolon before if".to_owned(),
            );
            // The condition is dropped.
            self.drop_expr(condition);
            return expr;
        }
        expr
    }

    fn parse_test_prec(&mut self, prec: usize) -> Expr {
        if !self.descend() {
            return Expr::other();
        }
        let expr = self.parse_test_prec_inner(prec);
        self.ascend();
        expr
    }

    fn parse_test_prec_inner(&mut self, prec: usize) -> Expr {
        if prec >= PRECEDENCE.len() {
            return self.parse_primary_with_suffix();
        }
        if self.kind() == Tok::Not && PRECEDENCE[prec].contains(&Tok::Not) {
            self.expect(Tok::Not);
            return self.parse_test_prec(prec).into_other();
        }
        self.parse_bin_op_expression(prec)
    }

    fn parse_bin_op_expression(&mut self, prec: usize) -> Expr {
        let mut x = self.parse_test_prec(prec + 1);
        let mut last: Option<Tok> = None;
        loop {
            if self.kind() == Tok::Not {
                self.expect(Tok::Not);
                if self.kind() != Tok::In {
                    self.syntax_error("expected 'in'");
                }
                self.lexer.kind = Some(Tok::NotIn);
            }
            let op = self.kind();
            if !PRECEDENCE[prec].contains(&op) {
                return x;
            }
            if let Some(last) = last
                && PRECEDENCE[prec].contains(&Tok::EqualsEquals)
            {
                let offset = self.lexer.start;
                self.report_error(
                    offset,
                    format!(
                        "Operator '{}' is not associative with operator '{}'. Use parens.",
                        last.name(),
                        op.name()
                    ),
                );
            }
            self.next_token();
            let y = self.parse_test_prec(prec + 1);
            // optimizeBinOpExpression: string literal + string literal.
            let folded = op == Tok::Plus && x.kind == ExprKind::Str && y.kind == ExprKind::Str;
            x = x.with(y).into_other();
            if folded {
                x.kind = ExprKind::Str;
            }
            last = Some(op);
        }
    }

    fn parse_lambda(&mut self, allow_cond: bool) -> Expr {
        let offset = self.expect(Tok::Lambda);
        self.check(offset, BuildCheck::Lambda);
        self.pruned += 1;
        let parameters = self.parse_parameters(false);
        self.check_parameters(parameters);
        self.expect(Tok::Colon);
        let loops = std::mem::take(&mut self.loop_depth);
        self.function_depth += 1;
        let body = if allow_cond {
            self.parse_test()
        } else {
            self.parse_test_no_cond()
        };
        self.function_depth -= 1;
        self.loop_depth = loops;
        self.pruned -= 1;
        body.into_other()
    }

    fn parse_test_no_cond(&mut self) -> Expr {
        if self.kind() == Tok::Lambda {
            return self.parse_lambda(false);
        }
        self.parse_test_prec(0)
    }

    fn parse_primary_with_suffix(&mut self) -> Expr {
        let mut expr = self.parse_primary();
        loop {
            match self.kind() {
                Tok::Dot => expr = self.parse_selector_suffix(expr),
                Tok::Lbracket => {
                    let index = self.parse_slice_suffix();
                    expr = expr.with(index).into_other();
                }
                Tok::Lparen => {
                    let arguments = self.parse_call_suffix();
                    expr = expr.with(arguments).into_other();
                }
                _ => return expr,
            }
        }
    }

    fn parse_selector_suffix(&mut self, expr: Expr) -> Expr {
        self.expect(Tok::Dot);
        if self.kind() == Tok::Identifier {
            self.parse_ident();
            return expr.into_other();
        }
        self.syntax_error("expected identifier after dot");
        self.sync_to(EXPR_TERMINATORS);
        expr
    }

    fn parse_call_suffix(&mut self) -> Expr {
        self.expect(Tok::Lparen);
        let mut all = Expr::other();
        if self.kind() != Tok::Rparen {
            all = self.parse_arguments();
        }
        self.expect(Tok::Rparen);
        all
    }

    fn parse_arguments(&mut self) -> Expr {
        let mut all = Expr::other();
        let mut seen = false;
        // Resolver.visit(CallExpression)'s argument checks.
        let mut seen_varargs = false;
        let mut seen_kwargs = false;
        let mut keywords: Option<Vec<String>> = None;
        while self.kind() != Tok::Rparen && self.kind() != Tok::Eof {
            if seen {
                if self.kind() == Tok::For {
                    self.syntax_error(
                        "Starlark does not support Python-style generator expressions",
                    );
                }
                self.expect(Tok::Comma);
                if self.kind() == Tok::Rparen {
                    break;
                }
            }
            let start = self.lexer.start;
            let (argument, expr) = self.parse_argument();
            all = all.with(expr);
            let message = match argument {
                Argument::Positional => {
                    if seen_varargs {
                        Some("positional argument may not follow *args".to_owned())
                    } else if seen_kwargs {
                        Some("positional argument may not follow **kwargs".to_owned())
                    } else if keywords.is_some() {
                        Some("positional argument may not follow keyword argument".to_owned())
                    } else {
                        None
                    }
                }
                Argument::Keyword(name) => {
                    let mut message = if seen_varargs {
                        Some(format!("keyword argument {name} may not follow *args"))
                    } else if seen_kwargs {
                        Some(format!("keyword argument {name} may not follow **kwargs"))
                    } else {
                        None
                    };
                    let names = keywords.get_or_insert_with(Vec::new);
                    if names.contains(&name) {
                        if let Some(first) = message.take() {
                            self.resolver_error(start, first);
                        }
                        message = Some(format!("duplicate keyword argument: {name}"));
                    } else {
                        names.push(name);
                    }
                    message
                }
                Argument::Star => {
                    let message = if seen_kwargs {
                        Some("*args may not follow **kwargs".to_owned())
                    } else if seen_varargs {
                        Some("multiple *args not allowed".to_owned())
                    } else {
                        None
                    };
                    seen_varargs = true;
                    message
                }
                Argument::StarStar => {
                    let message = seen_kwargs.then(|| "multiple **kwargs not allowed".to_owned());
                    seen_kwargs = true;
                    message
                }
            };
            if let Some(message) = message {
                self.resolver_error(start, message);
            }
            seen = true;
        }
        all
    }

    fn parse_argument(&mut self) -> (Argument, Expr) {
        if self.kind() == Tok::StarStar {
            let offset = self.next_token();
            let value = self.parse_test();
            self.check(
                offset,
                BuildCheck::StarStar {
                    literal_dict: value.kind == ExprKind::Dict,
                },
            );
            return (Argument::StarStar, value);
        }
        if self.kind() == Tok::Star {
            let offset = self.next_token();
            let value = self.parse_test();
            self.check(offset, BuildCheck::Star);
            return (Argument::Star, value);
        }
        let mut expr = self.parse_test();
        if let ExprKind::Ident(name) = expr.kind.clone()
            && self.kind() == Tok::Equals
        {
            // The keyword is a name, not a use.
            self.bind(&mut expr);
            self.next_token();
            let value = self.parse_test();
            return (Argument::Keyword(name), value);
        }
        (Argument::Positional, expr)
    }

    fn parse_slice_suffix(&mut self) -> Expr {
        self.expect(Tok::Lbracket);
        let mut all = Expr::other();
        if self.kind() != Tok::Colon {
            all = all.with(self.parse_expr());
            if self.kind() == Tok::Rbracket {
                self.expect(Tok::Rbracket);
                return all;
            }
        }
        self.expect(Tok::Colon);
        if self.kind() != Tok::Colon && self.kind() != Tok::Rbracket {
            all = all.with(self.parse_test());
        }
        if self.kind() == Tok::Colon {
            self.expect(Tok::Colon);
            if self.kind() != Tok::Rbracket {
                all = all.with(self.parse_test());
            }
        }
        self.expect(Tok::Rbracket);
        all
    }

    fn parse_for_loop_variables(&mut self) -> Vec<Expr> {
        let mut variables = vec![self.parse_primary_with_suffix()];
        if self.kind() != Tok::Comma {
            return variables;
        }
        while self.kind() == Tok::Comma {
            self.expect(Tok::Comma);
            if EXPR_LIST_TERMINATORS.contains(&self.kind()) {
                break;
            }
            variables.push(self.parse_primary_with_suffix());
        }
        variables
    }

    fn parse_comprehension_suffix(&mut self, open: usize, body: Expr, closing: Tok) -> Expr {
        let mut all = body;
        loop {
            match self.kind() {
                Tok::For => {
                    self.next_token();
                    let mut variables = self.parse_for_loop_variables();
                    self.expect(Tok::In);
                    let sequence = self.parse_test_prec(0);
                    for variable in &mut variables {
                        self.bind(variable);
                        all = all.with(std::mem::take(variable));
                    }
                    all = all.with(sequence);
                }
                Tok::If => {
                    self.next_token();
                    let condition = self.parse_test_no_cond();
                    all = all.with(condition);
                }
                kind if kind == closing => break,
                _ => {
                    self.syntax_error(&format!("expected '{}', 'for' or 'if'", closing.name()));
                    let end = self.sync_past(LIST_TERMINATORS);
                    return self.error_expression(open, end, vec![all]);
                }
            }
        }
        self.expect(closing);
        all.into_other()
    }

    fn parse_list_maker(&mut self) -> Expr {
        let open = self.expect(Tok::Lbracket);
        if self.kind() == Tok::Rbracket {
            self.next_token();
            return Expr::other();
        }
        let first = self.parse_test();
        match self.kind() {
            Tok::Rbracket => {
                self.next_token();
                first.into_other()
            }
            Tok::For => self.parse_comprehension_suffix(open, first, Tok::Rbracket),
            Tok::Comma => {
                let rest = self.parse_expr_list(true);
                let all = first.with(rest);
                if self.kind() == Tok::Rbracket {
                    self.next_token();
                    return all.into_other();
                }
                self.expect(Tok::Rbracket);
                let end = self.sync_past(LIST_TERMINATORS);
                self.error_expression(open, end, vec![all])
            }
            _ => {
                self.syntax_error("expected ',', 'for' or ']'");
                let end = self.sync_past(LIST_TERMINATORS);
                self.error_expression(open, end, vec![first])
            }
        }
    }

    fn parse_dict_expression(&mut self) -> Expr {
        let open = self.expect(Tok::Lbrace);
        if self.kind() == Tok::Rbrace {
            self.next_token();
            return Expr::of(ExprKind::Dict);
        }
        let entry = self.parse_dict_entry();
        if self.kind() == Tok::For {
            return self.parse_comprehension_suffix(open, entry, Tok::Rbrace);
        }
        let mut all = entry;
        if self.kind() == Tok::Comma {
            self.expect(Tok::Comma);
            while self.kind() != Tok::Rbrace {
                all = all.with(self.parse_dict_entry());
                if self.kind() == Tok::Comma {
                    self.next_token();
                } else {
                    break;
                }
            }
        }
        if self.kind() == Tok::Rbrace {
            self.next_token();
            all.kind = ExprKind::Dict;
            return all;
        }
        self.expect(Tok::Rbrace);
        let end = self.sync_past(DICT_TERMINATORS);
        self.error_expression(open, end, vec![all])
    }

    fn parse_dict_entry(&mut self) -> Expr {
        let key = self.parse_test();
        self.expect(Tok::Colon);
        let value = self.parse_test();
        key.with(value).into_other()
    }

    fn parse_string_literal(&mut self) -> Expr {
        self.next_token();
        if self.kind() == Tok::String {
            let offset = self.lexer.start;
            self.report_error(
                offset,
                "Implicit string concatenation is forbidden, use the + operator".to_owned(),
            );
        }
        Expr::of(ExprKind::Str)
    }

    /// An identifier; a misparsed one (`expected identifier`) is a binding
    /// or a type's, never resolved.
    fn parse_ident(&mut self) -> Expr {
        if self.kind() != Tok::Identifier {
            let start = self.lexer.start;
            let end = self.expect(Tok::Identifier);
            return Expr::of(ExprKind::Ident(self.lexer.slice(start, end.max(start))));
        }
        let name = match &self.lexer.value {
            Value::Text(text) => text.clone(),
            Value::None => String::new(),
        };
        self.next_token();
        Expr::of(ExprKind::Ident(name))
    }

    fn parse_primary(&mut self) -> Expr {
        if !self.descend() {
            return Expr::other();
        }
        let expr = self.parse_primary_inner();
        self.ascend();
        expr
    }

    /// (Each larger production in its own function: the frame of this one,
    /// which unary operators recurse through, stays small.)
    fn parse_primary_inner(&mut self) -> Expr {
        match self.kind() {
            Tok::Int | Tok::Float => {
                self.next_token();
                Expr::other()
            }
            Tok::String => self.parse_string_literal(),
            Tok::Identifier => self.parse_ident(),
            Tok::Lbracket => self.parse_list_maker(),
            Tok::Lbrace => self.parse_dict_expression(),
            Tok::Lparen => self.parse_parenthesized(),
            Tok::Minus | Tok::Plus | Tok::Tilde => {
                self.next_token();
                self.parse_primary_with_suffix().into_other()
            }
            Tok::Cast => self.parse_cast(),
            Tok::Isinstance => self.parse_isinstance(),
            Tok::Ellipsis => {
                if !self.inside_type_expr {
                    self.syntax_error("ellipsis ('...') is not allowed outside type expressions");
                }
                self.next_token();
                Expr::other()
            }
            _ => self.parse_missing_expression(),
        }
    }

    fn parse_parenthesized(&mut self) -> Expr {
        let open = self.next_token();
        if self.kind() == Tok::Rparen {
            self.next_token();
            return Expr::other();
        }
        let expr = self.parse_test();
        if self.kind() == Tok::Rparen {
            self.next_token();
            return expr;
        }
        if self.kind() == Tok::Comma {
            let rest = self.parse_expr_list(true);
            self.expect(Tok::Rparen);
            return expr.with(rest).into_other();
        }
        if self.kind() == Tok::For {
            self.syntax_error("Starlark does not support Python-style generator expressions");
        }
        self.expect(Tok::Rparen);
        let end = self.sync_to(EXPR_TERMINATORS);
        self.error_expression(open, end, vec![expr])
    }

    fn parse_cast(&mut self) -> Expr {
        let start = self.lexer.start;
        self.check_allow_type_syntax(start, Tok::Cast, &Value::None);
        self.expect(Tok::Cast);
        self.expect(Tok::Lparen);
        self.parse_type_expr_with_fallback();
        self.expect(Tok::Comma);
        let value = self.parse_test();
        if self.kind() == Tok::Comma {
            self.expect(Tok::Comma);
        }
        self.expect(Tok::Rparen);
        value.into_other()
    }

    fn parse_isinstance(&mut self) -> Expr {
        let start = self.lexer.start;
        self.check_allow_type_syntax(start, Tok::Isinstance, &Value::None);
        // Resolver.visit(IsInstanceExpression), its operands unvisited.
        let index = self.resolver_error(start, "isinstance() is not yet supported".to_owned());
        self.expect(Tok::Isinstance);
        self.expect(Tok::Lparen);
        let value = self.parse_test();
        self.drop_expr(value);
        self.expect(Tok::Comma);
        self.parse_type_expr_with_fallback();
        if self.kind() == Tok::Comma {
            self.expect(Tok::Comma);
        }
        self.expect(Tok::Rparen);
        Expr {
            kind: ExprKind::Other,
            refs: vec![index],
        }
    }

    fn parse_missing_expression(&mut self) -> Expr {
        let start = self.lexer.start;
        self.syntax_error("expected expression");
        let end = self.sync_to(EXPR_TERMINATORS);
        self.error_expression(start, end, Vec::new())
    }

    // --- type syntax ---

    /// Parser.checkAllowTypeSyntax.
    fn check_allow_type_syntax(&mut self, offset: usize, kind: Tok, value: &Value) -> bool {
        if self.type_syntax {
            true
        } else {
            self.syntax_error_at(offset, kind, value, "type annotations are disallowed");
            false
        }
    }

    fn maybe_parse_type_annotation_after(&mut self, expected: Tok) -> Option<Expr> {
        if self.kind() == expected {
            let (offset, kind, value) = (self.lexer.start, self.kind(), self.lexer.value.clone());
            if self.check_allow_type_syntax(offset, kind, &value) {
                self.next_token();
                return Some(self.parse_type_expr_with_fallback());
            }
        }
        None
    }

    fn parse_optional_type_parameters(&mut self) {
        if self.kind() == Tok::Lbracket {
            let (offset, kind, value) = (self.lexer.start, self.kind(), self.lexer.value.clone());
            self.check_allow_type_syntax(offset, kind, &value);
            self.next_token();
            let mut names: Vec<String> = Vec::new();
            self.parse_type_parameter(&mut names);
            while self.kind() != Tok::Rbracket && self.kind() != Tok::Eof {
                self.expect(Tok::Comma);
                if self.kind() == Tok::Rbracket {
                    break;
                }
                self.parse_type_parameter(&mut names);
            }
            self.expect(Tok::Rbracket);
        }
    }

    fn parse_type_parameter(&mut self, names: &mut Vec<String>) {
        let (offset, kind, value) = (self.lexer.start, self.kind(), self.lexer.value.clone());
        if let ExprKind::Ident(name) = self.parse_ident().kind
            && is_valid_identifier(&name)
        {
            if names.contains(&name) {
                self.syntax_error_at(offset, kind, &value, "duplicate type parameter");
            } else {
                names.push(name);
            }
        }
    }

    /// A type expression; not resolved (resolveTypeSyntax is off).
    fn parse_type_expr_with_fallback(&mut self) -> Expr {
        let was = std::mem::replace(&mut self.inside_type_expr, true);
        let expr = if self.type_syntax {
            // tolerateInvalidTypeExpressions: any expression but a tuple.
            self.parse_test()
        } else {
            self.parse_type_expr();
            Expr::other()
        };
        self.inside_type_expr = was;
        expr
    }

    fn parse_type_expr(&mut self) {
        if self.kind() != Tok::Identifier {
            let start = self.lexer.start;
            self.syntax_error("expected a type");
            let end = self.sync_to(EXPR_TERMINATORS);
            self.error_expression(start, end, Vec::new());
            return;
        }
        self.parse_ident();
        if self.kind() == Tok::Lbracket {
            self.parse_type_application();
        }
        while self.kind() == Tok::Pipe {
            self.next_token();
            self.parse_ident();
            if self.kind() == Tok::Lbracket {
                self.parse_type_application();
            }
        }
    }

    fn parse_type_argument(&mut self) {
        if self.descend() {
            self.parse_type_argument_inner();
            self.ascend();
        }
    }

    fn parse_type_argument_inner(&mut self) {
        match self.kind() {
            Tok::Lbracket => {
                self.expect(Tok::Lbracket);
                if self.kind() != Tok::Rbracket {
                    self.parse_type_argument();
                }
                while self.kind() != Tok::Rbracket && self.kind() != Tok::Eof {
                    self.expect(Tok::Comma);
                    if self.kind() == Tok::Rbracket {
                        break;
                    }
                    self.parse_type_argument();
                }
                self.next_token();
            }
            Tok::Lbrace => {
                self.expect(Tok::Lbrace);
                if self.kind() != Tok::Rbrace {
                    self.parse_type_dict_entry();
                }
                while self.kind() != Tok::Rbrace && self.kind() != Tok::Eof {
                    self.expect(Tok::Comma);
                    if self.kind() == Tok::Rbrace {
                        break;
                    }
                    self.parse_type_dict_entry();
                }
                self.next_token();
            }
            Tok::Lparen => {
                self.expect(Tok::Lparen);
                self.expect(Tok::Rparen);
            }
            Tok::String => {
                self.parse_string_literal();
            }
            Tok::Ellipsis => {
                self.parse_primary();
            }
            Tok::Identifier => self.parse_type_expr(),
            _ => {
                let start = self.lexer.start;
                self.syntax_error("expected a type argument");
                let end = self.sync_to(EXPR_TERMINATORS);
                self.error_expression(start, end, Vec::new());
            }
        }
    }

    fn parse_type_dict_entry(&mut self) {
        if self.kind() == Tok::String {
            self.parse_string_literal();
        } else {
            let start = self.lexer.start;
            self.syntax_error(&format!("expected {}", Tok::String.name()));
            let end = self.sync_to(EXPR_TERMINATORS);
            self.error_expression(start, end, Vec::new());
        }
        self.expect(Tok::Colon);
        self.parse_type_argument();
    }

    fn parse_type_application(&mut self) {
        self.expect(Tok::Lbracket);
        self.parse_type_argument();
        while self.kind() != Tok::Rbracket && self.kind() != Tok::Eof {
            self.expect(Tok::Comma);
            self.parse_type_argument();
        }
        self.expect(Tok::Rbracket);
    }
}

/// A function's parameter (Parameter.java) at its offset (an identifier's,
/// a `*`'s or `**`'s), with its name.
enum Parameter {
    Mandatory(usize, String),
    Optional(usize, String),
    Star(usize, Option<String>),
    StarStar(usize, String),
}

/// A call argument's form (Resolver.visit(CallExpression)).
enum Argument {
    Positional,
    Keyword(String),
    Star,
    StarStar,
}

/// Identifier.isValid.
fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(source: &str, kind: FileKind) -> Vec<String> {
        errors(source, kind)
            .into_iter()
            .map(|error| format!("{}:{}: {}", error.line, error.column, error.message))
            .collect()
    }

    /// Each source's errors as genuine Bazel 9.3.1 reports them (`query
    /// --keep_going` over one package per source: the BUILD file, or the
    /// `defs.bzl` its BUILD file loads), without the Resolver's name
    /// resolution (`a b c …`: `name 'a' is not defined`) and `cannot assign
    /// to` (`y == 2 = 3`), which the port does not make (declared).
    #[test]
    fn errors_match_genuine() {
        let cases: &[(&str, FileKind, &[&str])] = &[
            (
                "x = (1,\n",
                FileKind::Build,
                &["2:1: syntax error at 'newline': expected )"],
            ),
            (
                "x = 1\n  y = 2\n",
                FileKind::Build,
                &["2:2: indentation error"],
            ),
            (
                "x = \"abc\n",
                FileKind::Build,
                &["1:5: unclosed string literal"],
            ),
            (
                "x = '''abc\n",
                FileKind::Build,
                &["1:5: unclosed string literal"],
            ),
            (
                "x = \"\\q\"\n",
                FileKind::Build,
                &["1:7: invalid escape sequence: \\q. Use '\\\\' to insert '\\'."],
            ),
            (
                "x = 0777\n",
                FileKind::Build,
                &["1:5: invalid octal literal: 0777 (use '0o777')"],
            ),
            (
                "x = 1 $ 2\n",
                FileKind::Build,
                &[
                    "1:7: invalid character: '$'",
                    "1:9: syntax error at '2': expected newline",
                ],
            ),
            (
                "a = []\nlen(*a)\n",
                FileKind::Build,
                &[
                    "2:5: *args arguments are not allowed in BUILD files. Pass the arguments in explicitly.",
                ],
            ),
            (
                "k = {}\nlen(**k)\n",
                FileKind::Build,
                &[
                    "2:5: **kwargs arguments are not allowed in BUILD files. Pass the arguments in explicitly.",
                    "2:5: **kwargs arguments must be a literal dict in BUILD files.",
                ],
            ),
            (
                "f = lambda: 1\n",
                FileKind::Build,
                &[
                    "1:5: functions may not be defined in BUILD files. You may move the function to a .bzl file and load it.",
                ],
            ),
            (
                "def f():\n    pass\n",
                FileKind::Build,
                &[
                    "1:1: functions may not be defined in BUILD files. You may move the function to a .bzl file and load it.",
                ],
            ),
            (
                "if True:\n    x = 1\n",
                FileKind::Build,
                &[
                    "1:1: `if` statements are not allowed in BUILD files. You may move conditional logic to a function definition (in a .bzl file), or use an `if` expression for simple cases.",
                ],
            ),
            (
                "for x in []:\n    pass\n",
                FileKind::Build,
                &[
                    "1:1: `for` statements are not allowed in BUILD files. You may inline the loop, move it to a function definition (in a .bzl file), or as a last resort use a list comprehension.",
                ],
            ),
            (
                "x = 1 +\n",
                FileKind::Build,
                &["1:8: syntax error at 'newline': expected expression"],
            ),
            (
                "dict(a=1, 2)\n",
                FileKind::Build,
                &["1:11: positional argument may not follow keyword argument"],
            ),
            (
                "return 1\n",
                FileKind::Bzl,
                &["1:1: return statements must be inside a function"],
            ),
            (
                "x = 1\nload(':a.bzl', 'b')\n",
                FileKind::Bzl,
                &[
                    "2:1: load statements must appear before any other statement",
                    "1:1: \tfirst non-load statement appears here",
                ],
            ),
            (
                "def f():\n    load(':a.bzl', 'b')\n",
                FileKind::Bzl,
                &["2:5: load statement not at top level"],
            ),
            (
                "break\n",
                FileKind::Bzl,
                &["1:1: break statement must be inside a for loop"],
            ),
            (
                "if True:\n    x = 1\n",
                FileKind::Bzl,
                &[
                    "1:1: if statements are not allowed at the top level. You may move it inside a function or use an if expression (x if condition else y).",
                ],
            ),
            (
                "for x in []:\n    pass\n",
                FileKind::Bzl,
                &[
                    "1:1: for loops are not allowed at the top level. You may move it inside a function or use a comprehension, [f(x) for x in sequence]",
                ],
            ),
            (
                "while True:\n    pass\n",
                FileKind::Bzl,
                &[
                    "1:1: 'while' not supported, use 'for' instead",
                    "1:1: syntax error at 'while': expected expression",
                ],
            ),
            (
                "x = 1\n\ty = 2\n",
                FileKind::Bzl,
                &[
                    "2:2: Tab characters are not allowed for indentation. Use spaces instead.",
                    "2:1: indentation error",
                    "2:1: contains syntax errors",
                ],
            ),
            (
                "def f():\n    x = (\n",
                FileKind::Bzl,
                &[
                    "2:10: syntax error at 'newline': expected expression",
                    "2:9: contains syntax errors",
                ],
            ),
            (
                "a b c d e f g h i\n",
                FileKind::Bzl,
                &["1:3: syntax error at 'b': expected newline"],
            ),
            (
                "x = )\ny = )\nz = )\nw = )\nv = )\nu = )\nt = )\n",
                FileKind::Bzl,
                &[
                    "1:5: indentation error",
                    "1:5: syntax error at ')': expected expression",
                    "2:5: indentation error",
                    "3:5: indentation error",
                    "3:5: syntax error at ')': expected expression",
                    "4:5: indentation error",
                    "5:5: indentation error",
                    "5:5: syntax error at ')': expected expression",
                    "6:5: indentation error",
                    "7:5: indentation error",
                    "7:5: syntax error at ')': expected expression",
                    "1:5: contains syntax errors",
                    "3:5: contains syntax errors",
                    "5:5: contains syntax errors",
                    "7:5: contains syntax errors",
                ],
            ),
            (
                "a = []\nb = 1\ndef f():\n    pass\nf(*a, b)\n",
                FileKind::Bzl,
                &["5:7: positional argument may not follow *args"],
            ),
            (
                "x = 1 if 2\n",
                FileKind::Bzl,
                &["1:5: missing else clause in conditional expression or semicolon before if"],
            ),
            (
                "x = [1, 2\n",
                FileKind::Bzl,
                &[
                    "2:1: syntax error at 'newline': expected ]",
                    "1:5: contains syntax errors",
                ],
            ),
            (
                "x = {1: 2\n",
                FileKind::Bzl,
                &[
                    "2:1: syntax error at 'newline': expected }",
                    "1:5: contains syntax errors",
                ],
            ),
            (
                "def f(x: int) -> str:\n    return x\nx = 1 +\n",
                FileKind::Bzl,
                &[
                    "3:8: syntax error at 'newline': expected expression",
                    "3:8: contains syntax errors",
                ],
            ),
            (
                "def f():\n    return 1\n  x = 2\n",
                FileKind::Bzl,
                &["3:2: indentation error"],
            ),
            (
                "x = 'a' 'b'\n",
                FileKind::Bzl,
                &[
                    "1:9: Implicit string concatenation is forbidden, use the + operator",
                    "1:9: syntax error at '\"b\"': expected newline",
                ],
            ),
            (
                "x = [1, 2,, 3]\n",
                FileKind::Bzl,
                &[
                    "1:11: syntax error at ',': expected expression",
                    "1:11: contains syntax errors",
                ],
            ),
            (
                "def f(a, a):\n    pass\n",
                FileKind::Bzl,
                &["1:10: duplicate parameter: a"],
            ),
            ("x = 1\ny == 2 = 3\n", FileKind::Bzl, &[]),
            (
                "def f(a=1, b):\n    pass\n",
                FileKind::Bzl,
                &["1:12: required positional parameter b may not follow an optional parameter"],
            ),
            (
                "def f(**k, a):\n    pass\n",
                FileKind::Bzl,
                &["1:12: required parameter a may not follow **k"],
            ),
            (
                "def f(*, **k):\n    pass\n",
                FileKind::Bzl,
                &["1:7: bare * must be followed by keyword-only parameters"],
            ),
            (
                "def f(*a, *b):\n    pass\n",
                FileKind::Bzl,
                &["1:11: multiple * parameters not allowed"],
            ),
            (
                "f = lambda a, a: 1\n",
                FileKind::Bzl,
                &["1:15: duplicate parameter: a"],
            ),
            (
                "def f(**k, **j):\n    pass\n",
                FileKind::Bzl,
                &["1:12: multiple ** parameters not allowed"],
            ),
            (
                "def f(*a, a):\n    pass\n",
                FileKind::Bzl,
                &["1:7: duplicate parameter: a"],
            ),
            (
                "def f(**k, *a, b=2):\n    pass\n",
                FileKind::Bzl,
                &[
                    "1:12: * parameter may not follow **k",
                    "1:16: optional parameter may not follow **k",
                ],
            ),
        ];
        for (source, kind, expected) in cases {
            assert_eq!(rendered(source, *kind), *expected, "{source:?} ({kind:?})");
        }
    }

    thread_local! {
        /// The lowest stack address [`note_stack`] saw on this thread.
        static STACK_LOW: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }

    /// Note how deep the stack is ([`Parser::descend`], tests only).
    pub(super) fn note_stack() {
        let marker = 0u8;
        let address = std::hint::black_box(std::ptr::addr_of!(marker)) as usize;
        STACK_LOW.with(|low| low.set(low.get().min(address)));
    }

    /// S1 of the review: input nested deeper than MAX_DEPTH makes the port
    /// report nothing (native's message stands; Bazel would report a
    /// StackOverflowError), on the smallest thread that runs it (a 2 MiB
    /// stack) with room to spare, whatever recursion the nesting goes
    /// through.
    #[test]
    fn deep_nesting_falls_back_to_native() {
        let chain = |prefix: &str, count: usize, rest: &str| {
            format!("z = 1 2\nx = {}{rest}\n", prefix.repeat(count))
        };
        let cases: Vec<(&str, String, FileKind)> = vec![
            ("not", chain("not ", 50_000, "1"), FileKind::Build),
            (
                "if/else",
                chain("1 if 1 else ", 50_000, "1"),
                FileKind::Build,
            ),
            ("lambda", chain("lambda: ", 50_000, "1"), FileKind::Bzl),
            ("paren", chain("(", 50_000, "1"), FileKind::Build),
            ("list", chain("[", 50_000, "1"), FileKind::Build),
            ("dict", chain("{1: ", 50_000, "1"), FileKind::Build),
            ("call", chain("f(", 50_000, "1"), FileKind::Build),
            ("index", chain("a[", 50_000, "1"), FileKind::Build),
            ("unary", chain("-", 50_000, "1"), FileKind::Build),
            (
                "comprehension",
                chain("[x for x in ", 50_000, "1"),
                FileKind::Build,
            ),
            (
                "type",
                format!("type X = a{}\n", "[".repeat(100_000)),
                FileKind::Bzl,
            ),
            (
                "default",
                format!("def f(a = {}1):\n    pass\n", "(".repeat(50_000)),
                FileKind::Bzl,
            ),
            (
                "suite",
                (0..3_000)
                    .map(|depth| format!("{}if x:\n", " ".repeat(depth)))
                    .collect::<String>()
                    + &" ".repeat(3_000)
                    + "pass\n",
                FileKind::Bzl,
            ),
        ];
        for (name, source, kind) in cases {
            let (used, errors) = std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || {
                    let base = 0u8;
                    let top = std::hint::black_box(std::ptr::addr_of!(base)) as usize;
                    let errors = errors(&source, kind);
                    (
                        top.saturating_sub(STACK_LOW.with(std::cell::Cell::get)),
                        errors,
                    )
                })
                .unwrap()
                .join()
                .unwrap();
            assert_eq!(errors, [], "{name}");
            // Debug builds use about 1 KiB per level (release far less).
            assert!(used < 1 << 20, "{name}: {used} bytes of stack");
        }
        // Nesting below the limit is reported.
        assert_eq!(
            rendered(
                &format!("x = {}1 2{}\n", "(".repeat(30), ")".repeat(30)),
                FileKind::Build
            ),
            ["1:37: syntax error at '2': expected )"]
        );
    }

    /// B109: the vendored parser stops at its nesting limit with an
    /// `ErrorKind::StackOverflow` error (Bazel's StackOverflowError), on a
    /// thread of the smallest stack that parses and evaluates Starlark (8
    /// MiB), and nesting below the limit parses; the error is reported in
    /// Bazel's words at its position.
    #[test]
    fn starlark_parser_stops_at_its_nesting_limit() {
        use starlark::syntax::{AstModule, Dialect};
        // Below the unoptimized build's limit (100 levels; three per
        // lambda, four per `.method()`), then far beyond any.
        type Chain = (&'static str, fn(usize) -> String, usize);
        let chains: [Chain; 10] = [
            ("not", |n| "not ".repeat(n) + "True", 80),
            ("if/else", |n| "1 if True else ".repeat(n) + "1", 80),
            ("lambda", |n| "lambda: ".repeat(n) + "1", 25),
            ("minus", |n| "-".repeat(n) + "1", 80),
            ("paren", |n| "(".repeat(n) + "1" + &")".repeat(n), 80),
            ("list", |n| "[".repeat(n) + "1" + &"]".repeat(n), 80),
            ("dict", |n| "{1: ".repeat(n) + "1" + &"}".repeat(n), 80),
            ("plus", |n| vec!["1"; n].join(" + "), 80),
            ("method", |n| "\"a\"".to_owned() + &".upper()".repeat(n), 20),
            ("call", |n| "len(".repeat(n) + "[]" + &")".repeat(n), 40),
        ];
        for (name, chain, shallow) in chains {
            let (shallow, deep) = std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn(move || {
                    let dialect = Dialect {
                        enable_lambda: true,
                        ..Dialect::Extended
                    };
                    let parse = |n: usize| {
                        AstModule::parse("x.bzl", format!("X = {}\n", chain(n)), &dialect)
                    };
                    let shallow = parse(shallow).map(drop).map_err(|error| error.to_string());
                    let deep = match parse(50_000) {
                        Ok(_) => None,
                        Err(error) => Some((
                            matches!(error.kind(), starlark::ErrorKind::StackOverflow(_)),
                            error.span().map(|span| span.span.begin().get()),
                        )),
                    };
                    (shallow, deep)
                })
                .unwrap()
                .join()
                .unwrap();
            assert_eq!(shallow, Ok(()), "{name}");
            let Some((overflow, offset)) = deep else {
                panic!("{name}: 50,000 levels parsed");
            };
            assert!(overflow, "{name}: not the nesting limit's error");
            assert!(offset.is_some(), "{name}: no position");
        }
        let error = stack_overflow("/w/p/BUILD", "x = 1\nX = not not", 16, false);
        assert_eq!((error.line, error.column), (2, 11));
        assert_eq!(
            error.message,
            "internal error: stack overflow in Starlark parser. Please report the bug and include the text of /w/p/BUILD."
        );
        // A column counts Latin-1 chars: the bytes of UTF-8 text, the chars
        // of text decoded already.
        assert_eq!(stack_overflow("p", "x = '\u{e9}' (", 10, false).column, 11);
        assert_eq!(
            stack_overflow("p", "x = '\u{c3}\u{a9}' (", 12, true).column,
            11
        );
    }

    /// The stack a parsed program compiles and evaluates on in these tests:
    /// half the smallest thread bazel-rs evaluates Starlark on (the 8 MiB
    /// main thread), the margin the parser's limit keeps.
    const RUN_STACK: usize = 4 << 20;

    /// The vendored parser's `MAX_NESTING` (parser_rd.rs, not exported):
    /// the tree's height bound in weighted levels.
    const MAX_NESTING: usize = if cfg!(debug_assertions) { 100 } else { 800 };

    /// The depth `ast`'s expressions are compiled at, counted without
    /// recursion: each expression one level below its parent, but for a
    /// comprehension's clauses, which the compiler writes one inside the
    /// other (ClauseCompiled::write_bc): clause j's expressions j levels
    /// deeper, the element below all of them (review 2: the tree's height
    /// alone does not show it).
    fn compiled_depth(ast: &starlark::syntax::AstModule) -> usize {
        use starlark::syntax::ast::{ClauseP, Expr};
        let mut stack = Vec::new();
        ast.statement().visit_expr(|expr| stack.push((expr, 1)));
        let mut height = 0;
        while let Some((expr, depth)) = stack.pop() {
            height = height.max(depth);
            let (for_clause, clauses) = match &expr.node {
                Expr::ListComprehension(element, for_clause, clauses) => {
                    stack.push((&**element, depth + 1 + 1 + clauses.len()));
                    (for_clause, clauses)
                }
                Expr::DictComprehension(entry, for_clause, clauses) => {
                    stack.push((&entry.0, depth + 1 + 1 + clauses.len()));
                    stack.push((&entry.1, depth + 1 + 1 + clauses.len()));
                    (for_clause, clauses)
                }
                _ => {
                    expr.visit_expr(|child| stack.push((child, depth + 1)));
                    continue;
                }
            };
            stack.push((&for_clause.over, depth + 1));
            for (j, clause) in clauses.iter().enumerate() {
                match clause {
                    ClauseP::For(for_clause) => stack.push((&for_clause.over, depth + 2 + j)),
                    ClauseP::If(condition) => stack.push((condition, depth + 2 + j)),
                }
            }
        }
        height
    }

    /// What became of `source` (a `.bzl` module with `a`, `l`, `s` and `f`
    /// in scope): parsed on a 2 MiB thread — the smallest — its compiled
    /// depth measured ([`compiled_depth`]) and the tree dropped there (Ok),
    /// or the nesting limit's error (Err(true)) or another error
    /// (Err(false)); when it
    /// parsed, compiled and evaluated on a [`RUN_STACK`] thread (half the
    /// smallest that evaluates Starlark). A stack overflow aborts the test
    /// process.
    fn parse_and_run(source: String) -> Result<usize, bool> {
        // (Compilation and evaluation recurse where the tree does not: a
        // comprehension's clauses, side by side in it, are compiled one
        // inside the other. A tree the parser accepted must compile and
        // evaluate within RUN_STACK whatever its shape.)
        use starlark::syntax::{AstModule, Dialect};
        let program = format!(
            "a = 1\nl = [1]\ns = \"s\"\ndef f(*args, **kwargs):\n    return 1\nX = {source}\n"
        );
        let dialect = || Dialect {
            enable_lambda: true,
            ..Dialect::Extended
        };
        let parsed = {
            let program = program.clone();
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(
                    move || match AstModule::parse("x.bzl", program, &dialect()) {
                        Ok(ast) => Ok(compiled_depth(&ast)),
                        Err(error) => Err(matches!(
                            error.kind(),
                            starlark::ErrorKind::StackOverflow(_)
                        )),
                    },
                )
                .unwrap()
                .join()
                .unwrap()
        };
        if parsed.is_ok() {
            std::thread::Builder::new()
                .stack_size(RUN_STACK)
                .spawn(move || {
                    let ast = AstModule::parse("x.bzl", program, &dialect()).unwrap();
                    let globals = starlark::environment::Globals::standard();
                    starlark::environment::Module::with_temp_heap(|module| {
                        let mut eval = starlark::eval::Evaluator::new(&module);
                        let _ = eval.eval_module(ast, &globals);
                    });
                })
                .unwrap()
                .join()
                .unwrap();
        }
        parsed
    }

    /// Review blocker 1 (B109): a node over a left side the production
    /// already built — a chain's operator, a suffix, a conditional — counts
    /// that side's height, so parenthesised chains of chains, calls,
    /// attribute chains and conditionals wrapping chains stay below the
    /// limit or fail with its error; the tree is never higher than the
    /// limit (plus the leaves' own levels). Review 2: so do comprehension
    /// clauses around a nested iterable or condition, counted where they
    /// compile.
    #[test]
    fn left_operands_count_their_height() {
        let m = MAX_NESTING - 20;
        let nested = |k: usize, wrap: &dyn Fn(String) -> String| {
            let mut x = "a".to_owned();
            for _ in 0..k {
                x = wrap(x);
            }
            x
        };
        let terms = |m: usize| " + a".repeat(m);
        type Wrap = Box<dyn Fn(String) -> String>;
        let forms: Vec<(&str, Wrap)> = vec![
            (
                "parens+infix",
                Box::new(move |x| format!("({x}){}", terms(m))),
            ),
            (
                "call+infix",
                Box::new(move |x| format!("f({x}){}", terms(m))),
            ),
            (
                "attributes+infix",
                Box::new(move |x| format!("({x}){}{}", ".upper".repeat(m / 4), terms(m / 2))),
            ),
            (
                "ternary",
                Box::new(move |x| format!("({x}{} if a else a)", terms(m))),
            ),
            (
                "index+infix",
                Box::new(move |x| format!("l[{x}]{}", terms(m))),
            ),
            (
                "comprehension+infix",
                Box::new(move |x| format!("[{x}{} for b in l]", terms(m))),
            ),
            // Review 2: a clause's iterable or condition is compiled inside
            // the clauses before it (the tree's height does not show it).
            (
                "clauses+iterable",
                Box::new(move |x| format!("[1{} for c in {x}]", " for b in l".repeat(m))),
            ),
            (
                "clauses+condition",
                Box::new(move |x| format!("[1 for b in l{} if {x}]", " if a".repeat(m))),
            ),
            (
                "dict clauses+iterable",
                Box::new(move |x| format!("{{1: 1{} for c in {x}}}", " for b in l".repeat(m))),
            ),
        ];
        for (name, wrap) in &forms {
            for k in [1, 2, 4, 40] {
                match parse_and_run(nested(k, wrap)) {
                    Ok(depth) => assert!(
                        depth <= MAX_NESTING + 4,
                        "{name} x{k}: compiled depth {depth} above the limit"
                    ),
                    Err(overflow) => assert!(overflow, "{name} x{k}: not the limit's error"),
                }
            }
            // Two of them exceed the limit.
            assert_eq!(parse_and_run(nested(2, wrap)), Err(true), "{name}");
        }
    }

    /// Random nestings of every construct, up to tens of thousands of
    /// tokens: each parses on a 2 MiB thread and, when it parsed, compiles
    /// and evaluates on a [`RUN_STACK`] one, without overflowing a stack,
    /// and the tree is never higher than the limit. (The compilation is
    /// and the compiled depth check shapes the tree's height does not show:
    /// comprehension clauses wrapping a nested iterable or condition,
    /// review 2.)
    #[test]
    fn random_nestings_never_overflow() {
        type Wrapper = dyn Fn(&str, usize) -> String;
        let wrappers: &[&Wrapper] = &[
            &|x, _| format!("({x})"),
            &|x, _| format!("[{x}]"),
            &|x, _| format!("[{x}, a]"),
            &|x, _| format!("{{a: {x}}}"),
            &|x, _| format!("{{{x}: a for b in l}}"),
            &|x, _| format!("f({x})"),
            &|x, _| format!("f(a, b = {x})"),
            &|x, _| format!("f({x})(a)"),
            &|x, _| format!("{x}.upper"),
            &|x, _| format!("({x}).upper()"),
            &|x, _| format!("{x}[0]"),
            &|x, _| format!("l[{x}]"),
            &|x, _| format!("l[{x}:]"),
            &|x, _| format!("-({x})"),
            &|x, _| format!("-{x}"),
            &|x, _| format!("not ({x})"),
            &|x, _| format!("not {x}"),
            &|x, _| format!("({x}) + a"),
            &|x, _| format!("a + ({x})"),
            &|x, _| format!("{x} + a"),
            &|x, _| format!("{x} * a == a"),
            &|x, _| format!("{x} in l"),
            &|x, _| format!("({x} if a else a)"),
            &|x, _| format!("(a if {x} else a)"),
            &|x, _| format!("(a if a else {x})"),
            &|x, _| format!("{x} if a else a"),
            &|x, _| format!("(lambda: {x})"),
            &|x, _| format!("(lambda b = {x}: b)"),
            &|x, _| format!("[{x} for b in l]"),
            &|x, _| format!("[a for b in l if {x}]"),
            &|x, _| format!("[a for b in {x}]"),
            &|x, _| format!("({x}, a)"),
            &|x, n| format!("({x}){}", " + a".repeat(n)),
            &|x, n| format!("[{x}{}]", " for b in l".repeat(n)),
            &|x, n| format!("[a{} for c in {x}]", " for b in l".repeat(n)),
            &|x, n| format!("{{a: a{} for c in {x}}}", " for b in l".repeat(n)),
            &|x, n| format!("[a for b in l{} if {x}]", " if a".repeat(n)),
            &|x, n| {
                format!(
                    "[a for b in l{} for c in l if {x}]",
                    " for b in l".repeat(n)
                )
            },
            &|x, n| format!("({x}){}", ".upper()".repeat(n)),
            &|x, n| format!("{}{x}", "not ".repeat(n)),
            &|x, n| format!("{}({x})", "-".repeat(n)),
            &|x, n| format!("{}{x}{}", "f(".repeat(n), ")".repeat(n)),
        ];
        // A fixed linear congruential sequence: the same cases every run.
        let mut seed: u64 = 0x5eed_b109;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % bound.max(1)
        };
        let (mut parsed, mut overflowed) = (0, 0);
        for case in 0..300 {
            let mut x = "a".to_owned();
            // A third deep (thousands of wrappers, long bursts), the rest
            // around the limit (up to 30 steps, whatever the limit).
            let deep = case % 3 == 0;
            let wraps = 1 + next(if deep { 3_000 } else { 30 });
            for _ in 0..wraps {
                let wrapper = wrappers[next(wrappers.len())];
                // A tenth of the steps a family: one wrapper repeated with
                // the same burst, both up to half the limit (wide: clauses
                // around a nested iterable make a tree L + N high, compiled
                // L × N deep before review 2) or up to its square root
                // (near the limit in both directions); else one wrapper,
                // a short burst (long ones in deep cases).
                let (repeat, burst) = match next(20) {
                    0 => (1 + next(MAX_NESTING / 2), 1 + next(MAX_NESTING / 2)),
                    1 => (1 + next(MAX_NESTING.isqrt()), 1 + next(MAX_NESTING.isqrt())),
                    _ => {
                        let long = deep && next(10) == 0;
                        (1, 1 + next(if long { 2_000 } else { 4 }))
                    }
                };
                for _ in 0..repeat {
                    x = wrapper(&x, burst);
                    if x.len() > 400_000 {
                        break;
                    }
                }
                if x.len() > 400_000 {
                    break;
                }
            }
            match parse_and_run(x) {
                Ok(depth) => {
                    assert!(
                        depth <= MAX_NESTING + 4,
                        "case {case}: compiled depth {depth} above the limit"
                    );
                    parsed += 1;
                }
                Err(true) => overflowed += 1,
                Err(false) => {}
            }
        }
        // (Both outcomes are exercised.)
        eprintln!("random nestings: {parsed} parsed, {overflowed} overflowed");
        assert!(
            parsed > 50 && overflowed > 50,
            "{parsed} parsed, {overflowed} overflowed"
        );
    }

    /// S2 of the review: doc comment blocks cost the same each (the line
    /// starts are computed once): 40,000 blocks, quadratic before
    /// (14.8 s in a release build), take well under a second in release
    /// and a few in debug.
    #[test]
    fn doc_comment_blocks_are_linear() {
        let blocks = |count: usize| format!("x = )\n{}", "#: c\ny = 1\n".repeat(count));
        let time = |source: &str| {
            let started = std::time::Instant::now();
            assert!(!errors(source, FileKind::Bzl).is_empty());
            started.elapsed()
        };
        let small = time(&blocks(4_000));
        let large = time(&blocks(40_000));
        assert!(
            large < std::time::Duration::from_secs(10),
            "40,000 doc comment blocks: {large:?}"
        );
        // Ten times the blocks, not a hundred times the time.
        assert!(
            large < small * 30 + std::time::Duration::from_millis(200),
            "4,000 blocks {small:?}, 40,000 blocks {large:?}"
        );
    }

    #[test]
    fn report_is_located_events() {
        assert_eq!(
            report("/ws/p/BUILD", "x = 1 $ 2\n", FileKind::Build).as_deref(),
            Some(
                "/ws/p/BUILD:1:7: invalid character: '$'\n\
                 /ws/p/BUILD:1:9: syntax error at '2': expected newline"
            )
        );
        assert_eq!(report("/ws/p/BUILD", "x = 1\n", FileKind::Build), None);
        assert_eq!(
            bzl_failure("E1\nE2", "p/defs.bzl"),
            "E1\nE2\ncompilation of module 'p/defs.bzl' failed"
        );
        assert_eq!(
            package_load_failure(bzl_failure("E1", "p/defs.bzl"), "p"),
            "E1\nerror loading package 'p': compilation of module 'p/defs.bzl' failed"
        );
        assert_eq!(
            package_load_failure("other\nerror".to_owned(), "p"),
            "other\nerror"
        );
        assert_eq!(package_label("p", "x"), "//p:x");
        assert_eq!(package_label("@@r//p", "x"), "@@r//p:x");
    }
}
