/// Lightweight structured representation of a Kotlin/Java type expression
/// such as `StateFlow<List<UserNewsResource>>?`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeExpr {
    /// Simple or qualified base name without `?` or `<...>` (e.g. `StateFlow`, `com.foo.Bar`)
    pub base: String,
    /// Top-level generic type arguments (e.g. `["List<UserNewsResource>"]`)
    pub args: Vec<String>,
    pub nullable: bool,
    /// True for JVM/Kotlin array types written with a `[]`/`...` suffix (`String[]`, `int[]`).
    pub is_array: bool,
    /// Arguments of enclosing qualified segments, outermost first, keyed by the segment's
    /// position in `base`: `Outer<A>.Inner<B>` -> `[(0, "Outer", ["A"])]` with
    /// `base = "Outer.Inner"`, `args = ["B"]`.
    pub outer_args: Vec<(usize, String, Vec<String>)>,
}

impl TypeExpr {
    pub fn parse(raw: &str) -> Self {
        // Java wildcards are not type names: `? extends X` reads as `X`, `? super X` and a bare
        // `?` as `Any?` (#354). Normalize them before any base/argument splitting.
        let normalized = normalize_java_wildcards(raw);
        // Star projections have no usable type argument: erase each standalone `*` to the
        // declared upper bound `Any?` instead of leaking the literal `*` into hover/inference
        // (#113). This also normalizes nested occurrences like `Map<String, List<*>>`.
        let erased = erase_star_projections(&normalized);
        let mut s = erased.trim();
        let mut nullable = false;
        let mut is_array = false;
        // Strip trailing nullability and Java/Kotlin array suffixes in any order
        // (`String[]`, `int[]?`, `String?[]`, `T...`).
        loop {
            if let Some(rest) = s.strip_suffix('?') {
                nullable = true;
                s = rest.trim_end();
            } else if let Some(rest) = s.strip_suffix("[]") {
                is_array = true;
                s = rest.trim_end();
            } else if let Some(rest) = s.strip_suffix("...") {
                is_array = true;
                s = rest.trim_end();
            } else {
                break;
            }
        }
        // Fallback for a bare star that carried a nullability/array suffix (`*?`, `*[]`).
        if s == "*" {
            return Self {
                base: "Any".to_string(),
                args: Vec::new(),
                nullable: true,
                is_array,
                outer_args: Vec::new(),
            };
        }
        // Handle Kotlin function types `(A) -> B`, `((A) -> B)?`, `suspend (A) -> B`, or `Receiver.(A) -> B`
        if s.starts_with('(') || has_top_level_arrow(s) {
            return Self {
                base: s.to_string(),
                args: Vec::new(),
                nullable,
                is_array,
                outer_args: Vec::new(),
            };
        }

        if s.contains('<') {
            // Handle both `Map<(Int) -> Unit, Item>` and nested generics `Outer<Alpha>.Inner<Beta>`:
            // strip `<...>` from non-final qualified segments while keeping the final segment's
            // generic arguments as `args`!
            let segs = split_top_level_dots(s);
            let mut base_parts = Vec::with_capacity(segs.len());
            let mut last_args = Vec::new();
            let mut outer_args: Vec<(usize, String, Vec<String>)> = Vec::new();
            for (i, seg) in segs.iter().enumerate() {
                let is_last = i + 1 == segs.len();
                if let Some(lt) = seg.find('<') {
                    if let Some(gt) = find_matching_angle(seg, lt) {
                        let head = seg[..lt].trim();
                        let tail = seg[gt + 1..].trim();
                        if tail.is_empty() {
                            base_parts.push(head.to_string());
                        } else {
                            base_parts.push(format!("{head}{tail}"));
                        }
                        let seg_args = split_top_level_args(&seg[lt + 1..gt]);
                        if is_last && tail.is_empty() {
                            last_args = seg_args;
                        } else {
                            outer_args.push((i, head.to_string(), seg_args));
                        }
                        continue;
                    }
                }
                base_parts.push(seg.trim().to_string());
            }
            return Self {
                base: base_parts.join("."),
                args: last_args,
                nullable,
                is_array,
                outer_args,
            };
        }

        Self {
            base: s.to_string(),
            args: Vec::new(),
            nullable,
            is_array,
            outer_args: Vec::new(),
        }
    }

    pub fn simple_base(&self) -> &str {
        // Kotlin intersection types (`T & Any`) keep their full text in `base` so `format`
        // round-trips, but a lookup can only use the first component (#266).
        let base = first_intersection_component(&self.base);
        base.rsplit('.').next().unwrap_or(base)
    }

    /// Format this `TypeExpr` back into canonical Kotlin syntax, preserving nested generic arguments.
    pub fn format(&self) -> String {
        let mut out = if self.outer_args.is_empty() {
            if self.args.is_empty() {
                self.base.clone()
            } else {
                format!("{}<{}>", self.base, self.args.join(", "))
            }
        } else {
            // Re-attach recorded enclosing arguments to the segment they were parsed from.
            // Matching by name alone reattaches to the wrong repeated segment
            // (`Outer.Inner<B>.Outer<C>`), so the recorded segment index is authoritative.
            let segs: Vec<&str> = self.base.split('.').collect();
            let mut parts: Vec<String> = Vec::with_capacity(segs.len());
            for (i, seg) in segs.iter().enumerate() {
                let is_last = i + 1 == segs.len();
                if is_last {
                    if self.args.is_empty() {
                        parts.push((*seg).to_string());
                    } else {
                        parts.push(format!("{}<{}>", seg, self.args.join(", ")));
                    }
                    continue;
                }
                let args = self
                    .outer_args
                    .iter()
                    .find(|(pos, _, _)| *pos == i)
                    .map(|(_, _, args)| args.as_slice())
                    .unwrap_or(&[]);
                if args.is_empty() {
                    parts.push((*seg).to_string());
                } else {
                    parts.push(format!("{}<{}>", seg, args.join(", ")));
                }
            }
            parts.join(".")
        };
        if self.is_array {
            out.push_str("[]");
        }
        if self.nullable {
            out.push('?');
        }
        out
    }

    /// Recursively substitute generic type parameters (e.g. `A -> Alpha`, `B -> Beta`)
    /// in the base type, top-level arguments, and enclosing-segment arguments.
    pub fn substitute(&self, mapping: &[(String, String)]) -> TypeExpr {
        if mapping.is_empty() {
            return self.clone();
        }
        if self.args.is_empty() && self.outer_args.is_empty() {
            if let Some((_, replacement)) = mapping.iter().find(|(k, _)| k == &self.base) {
                let mut repl = TypeExpr::parse(strip_variance(replacement));
                if self.nullable {
                    repl.nullable = true;
                }
                if self.is_array {
                    repl.is_array = true;
                }
                return repl;
            }
            // Function types (`T.() -> Unit`, `(A, T) -> B`) are kept verbatim in `base`, so an
            // exact-base match can never fire: substitute each component structurally while
            // preserving modifiers/annotations in the prefix (#203).
            if has_top_level_arrow(&self.base) {
                if let Some(base) = substitute_function_type_base(&self.base, mapping) {
                    return TypeExpr {
                        base,
                        ..self.clone()
                    };
                }
                return TypeExpr {
                    base: substitute_identifiers(&self.base, mapping),
                    ..self.clone()
                };
            }
            // A grouped function type (`((T) -> Unit)?`) hides its arrow behind parens, so
            // `has_top_level_arrow` is false. Normalize the grouping away, substitute the
            // function type structurally, then re-wrap the grouping (#403).
            let core = unwrap_function_type(&self.base);
            if core != self.base && has_top_level_arrow(core) {
                let offset = core.as_ptr() as usize - self.base.as_ptr() as usize;
                let prefix = &self.base[..offset];
                let suffix = &self.base[offset + core.len()..];
                let subbed = substitute_function_type_base(core, mapping)
                    .unwrap_or_else(|| substitute_identifiers(core, mapping));
                return TypeExpr {
                    base: format!("{prefix}{subbed}{suffix}"),
                    ..self.clone()
                };
            }
            // Annotated simple types (`@JvmSuppressWildcards T`) never equal the bare type
            // parameter: strip annotations before matching (#203).
            let bare = strip_leading_annotations(&self.base);
            if bare != self.base {
                let mut repl = TypeExpr::parse(bare).substitute(mapping);
                if self.nullable {
                    repl.nullable = true;
                }
                return repl;
            }
            return self.clone();
        }
        TypeExpr {
            base: self.base.clone(),
            args: substitute_arg_list(&self.args, mapping),
            nullable: self.nullable,
            is_array: self.is_array,
            outer_args: self
                .outer_args
                .iter()
                .map(|(pos, head, args)| {
                    (*pos, head.clone(), substitute_arg_list(args, mapping))
                })
                .collect(),
        }
    }

    /// Extract the element/value type argument for common container/reactive types:
    /// `List<T>`, `Set<T>`, `Flow<T>`, `StateFlow<T>`, `State<T>`, `MutableState<T>`, `Result<T>`, `Lazy<T>`, `Sequence<T>`, `Array<T>`.
    pub fn unwrap_element_type(&self) -> Option<TypeExpr> {
        if self.is_array {
            return Some(TypeExpr {
                base: self.base.clone(),
                args: self.args.clone(),
                nullable: false,
                is_array: false,
                outer_args: Vec::new(),
            });
        }
        let b = self.simple_base();
        match b {
            "List" | "MutableList" | "Set" | "MutableSet" | "Collection" | "Iterable"
            | "Sequence" | "Array" | "Flow" | "StateFlow" | "MutableStateFlow" | "SharedFlow"
            | "MutableSharedFlow" | "State" | "MutableState" | "LiveData" | "MutableLiveData"
            | "IntState" | "LongState" | "FloatState" | "DoubleState" | "MutableIntState"
            | "MutableLongState" | "MutableFloatState" | "MutableDoubleState"
            | "Result" | "Lazy" | "Optional" | "Channel" | "ReceiveChannel" | "Deferred"
            | "PagingData" => self.args.first().map(|a| TypeExpr::parse(strip_variance(a))),
            "Map" | "MutableMap" => self
                .args
                .get(1)
                .map(|a| TypeExpr::parse(strip_variance(a))),
            _ => None,
        }
    }

    /// For a Kotlin lambda/function type `(A, B) -> R`, `((A, B) -> R)?`, `suspend (A) -> R`,
    /// or `Receiver.(A) -> R`, count its value parameters.
    pub fn function_arity(&self) -> Option<usize> {
        if let Some(args) = self.function_n_type_args() {
            return Some(args.len() - 1);
        }
        let s = unwrap_function_type(&self.base);
        let params_start = find_function_param_open_paren(s)?;
        let rest = &s[params_start..];
        let close = find_matching_paren(rest)?;
        let inside = rest[1..close].trim();
        if inside.is_empty() {
            Some(0)
        } else {
            Some(split_top_level_args(inside).len())
        }
    }

    /// For a Kotlin lambda/function type `(A, B) -> R`, `suspend (A) -> R`, `((A) -> R)?`,
    /// or `Receiver.(A) -> R`, extract its return type `R` (arrow-safe: `->` contains `>`).
    pub fn function_return_type(&self) -> Option<TypeExpr> {
        if let Some(args) = self.function_n_type_args() {
            return args.last().map(|a| TypeExpr::parse(a));
        }
        let s = unwrap_function_type(&self.base);
        let params_start = find_function_param_open_paren(s)?;
        let rest = &s[params_start..];
        let close = find_matching_paren(rest)?;
        let ret = rest[close + 1..].trim_start().strip_prefix("->")?.trim();
        Some(TypeExpr::parse(ret))
    }

    /// For a Kotlin lambda/function type `(A, B) -> R`, `suspend (A) -> R`, `((A) -> R)?`,
    /// or `Receiver.(A) -> R`, extract parameter `idx`.
    pub fn function_param_type(&self, idx: usize) -> Option<TypeExpr> {
        if let Some(args) = self.function_n_type_args() {
            // The last type argument is the return type, never a value parameter.
            if idx + 1 >= args.len() {
                return None;
            }
            return args.get(idx).map(|a| TypeExpr::parse(a));
        }
        let s = unwrap_function_type(&self.base);
        let params_start = find_function_param_open_paren(s)?;
        let rest = &s[params_start..];
        let close = find_matching_paren(rest)?;
        let inside = &rest[1..close];
        let params = split_top_level_args(inside);
        let p = params.get(idx)?;
        // Strip optional parameter name `name: Type` (only top-level `:`)
        let ty = strip_param_label(p);
        Some(TypeExpr::parse(ty))
    }

    /// For a Java/`kotlin.jvm.functions` style function type spelled `FunctionN<A, B, R>`
    /// (or `kotlin.FunctionN<A, B, R>`): N parameter types followed by the return type.
    /// `None` for every other type. This is the spelling found in Java `.class`
    /// `Signature` attributes and JVM bytecode descriptors.
    fn function_n_type_args(&self) -> Option<&[String]> {
        let simple = self.base.rsplit('.').next().unwrap_or(&self.base);
        let digits = simple.strip_prefix("Function")?;
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if self.args.is_empty() {
            return None;
        }
        Some(&self.args)
    }

    /// For a Kotlin function type `(input: String, count: Int) -> Unit`, return the
    /// source-level parameter label at `idx` (`input`, `count`). Parameter types without a
    /// label return `None`.
    pub fn function_param_name(&self, idx: usize) -> Option<String> {
        let s = unwrap_function_type(&self.base);
        let params_start = find_function_param_open_paren(s)?;
        let rest = &s[params_start..];
        let close = find_matching_paren(rest)?;
        let inside = &rest[1..close];
        let params = split_top_level_args(inside);
        let (label, _) = split_param_label(params.get(idx)?)?;
        if label.is_empty() || !label.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
        Some(label.to_string())
    }

    /// For a Kotlin function type `Receiver.(A) -> R`, `suspend Receiver.() -> R`,
    /// `@Composable (Receiver.() -> R)?`, extract the receiver type.
    pub fn function_receiver_type(&self) -> Option<TypeExpr> {
        let s = unwrap_function_type(&self.base);
        let dot_paren = find_top_level_dot_paren(s)?;
        let recv = s[..dot_paren].trim();
        if recv.is_empty() {
            return None;
        }
        Some(TypeExpr::parse(recv))
    }

    /// For a Kotlin 2.2 context-parameter function type `context(A, B) () -> R` (or
    /// `context(A) Receiver.() -> R`), extract the context parameter types in declaration
    /// order. Named context parameters (`context(c: Ctx)`) keep only the type.
    pub fn function_context_receiver_types(&self) -> Vec<TypeExpr> {
        let s = unwrap_function_type_keep_context(&self.base);
        let Some(rest) = s.strip_prefix("context") else {
            return Vec::new();
        };
        let rest = rest.trim_start();
        if !rest.starts_with('(') {
            return Vec::new();
        }
        let Some(close) = find_matching_paren(rest) else {
            return Vec::new();
        };
        split_top_level_args(&rest[1..close])
            .iter()
            .map(|p| TypeExpr::parse(strip_param_label(p)))
            .collect()
    }

    /// All implicit receiver types introduced by a function type, innermost first: the
    /// explicit extension receiver (if any), then context parameters. Kotlin resolves later
    /// context parameters closer than earlier ones, so they are returned in reverse order.
    pub fn function_receiver_types(&self) -> Vec<TypeExpr> {
        let mut out = Vec::new();
        if let Some(recv) = self.function_receiver_type() {
            out.push(recv);
        }
        out.extend(self.function_context_receiver_types().into_iter().rev());
        out
    }
}

/// Normalize Java wildcard type arguments: `? extends X` -> `X` (a read only ever yields an
/// `X`), `? super X` and a bare `?` -> `Any?`. A `?` that follows a type name is Kotlin
/// nullability and is left alone. Nested occurrences inside argument lists are handled.
fn normalize_java_wildcards(raw: &str) -> String {
    if !raw.contains('?') {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '?' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // A `?` starts a wildcard only where a type can begin; after a name/`>`/`]` it is
        // Kotlin nullability (`String?`, `List<Int>?`).
        let prev = chars[..i].iter().rev().find(|c| !c.is_whitespace()).copied();
        if !matches!(prev, None | Some('<') | Some(',') | Some('(')) {
            out.push('?');
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        let kw_start = j;
        while j < chars.len() && chars[j].is_alphabetic() {
            j += 1;
        }
        let kw: String = chars[kw_start..j].iter().collect();
        if kw == "extends" || kw == "super" {
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let bound_start = j;
            let mut depth = 0i32;
            let mut prev = '\0';
            while j < chars.len() {
                match chars[j] {
                    '<' => depth += 1,
                    // `->` contains `>`: never treat the arrow as the end of the bound.
                    '>' if prev == '-' => {}
                    '>' if depth == 0 => break,
                    '>' => depth -= 1,
                    ',' | ')' if depth == 0 => break,
                    _ => {}
                }
                prev = chars[j];
                j += 1;
            }
            let bound: String = chars[bound_start..j].iter().collect();
            if kw == "extends" {
                // A wildcard can be nested inside its own bound
                // (`List<? extends List<? extends Foo>>`), so normalize recursively.
                out.push_str(&normalize_java_wildcards(bound.trim()));
            } else {
                out.push_str("Any?");
            }
            i = j;
            continue;
        }
        out.push_str("Any?");
        i += 1;
    }
    out
}

fn erase_star_projections(raw: &str) -> String {
    if !raw.contains('*') {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() + 4);
    for (i, &ch) in chars.iter().enumerate() {
        if ch != '*' {
            out.push(ch);
            continue;
        }
        let prev = chars[..i].iter().rev().find(|c| !c.is_whitespace()).copied();
        let next = chars[i + 1..]
            .iter()
            .find(|c| !c.is_whitespace())
            .copied();
        // A `*` is a star projection only where a type argument can start/end.
        let prev_ok = matches!(prev, None | Some('<') | Some(',') | Some('('));
        let next_ok = matches!(next, None | Some('>') | Some(',') | Some(')'));
        if prev_ok && next_ok {
            out.push_str("Any?");
        } else {
            out.push('*');
        }
    }
    out
}

/// Replace whole identifier tokens matching a type-parameter name, leaving longer names and
/// punctuation untouched. Used for function-type spellings kept verbatim in `TypeExpr.base`.
fn substitute_identifiers(s: &str, mapping: &[(String, String)]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(ch) = rest.chars().next() {
        if ch == '_' || ch.is_alphanumeric() {
            let end = rest
                .char_indices()
                .find(|(_, c)| !(*c == '_' || c.is_alphanumeric()))
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            let word = &rest[..end];
            match mapping.iter().find(|(k, _)| k == word) {
                Some((_, replacement)) => out.push_str(replacement),
                None => out.push_str(word),
            }
            rest = &rest[end..];
        } else {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn substitute_arg_list(args: &[String], mapping: &[(String, String)]) -> Vec<String> {
    args.iter()
        .map(|a| {
            let trimmed = a.trim();
            let (prefix, inner) = if let Some(rest) = trimmed.strip_prefix("out ") {
                ("out ", rest.trim())
            } else if let Some(rest) = trimmed.strip_prefix("in ") {
                ("in ", rest.trim())
            } else {
                ("", trimmed)
            };
            let subbed = TypeExpr::parse(inner).substitute(mapping).format();
            if prefix.is_empty() {
                subbed
            } else {
                format!("{prefix}{subbed}")
            }
        })
        .collect()
}

/// Strip leading annotations (optionally with use-site targets and arguments) from a type
/// expression: `@JvmSuppressWildcards T` -> `T`, `@get:Composable Box<T>` -> `Box<T>`.
fn strip_leading_annotations(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        if !t.starts_with('@') {
            return t;
        }
        let rest = &t[1..];
        let end = rest
            .char_indices()
            .find(|(_, c)| !(*c == '_' || c.is_alphanumeric() || *c == '.' || *c == ':'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let after = rest[end..].trim_start();
        if after.starts_with('(') {
            if let Some(close) = find_matching_paren(after) {
                s = &after[close + 1..];
                continue;
            }
        }
        s = after;
    }
}

/// Structurally substitute type parameters inside a function type kept verbatim in
/// `TypeExpr::base` (`T.() -> Unit`, `suspend (A, T) -> B`, `@Composable T.(Int) -> R`),
/// preserving modifiers/annotations in the prefix.
fn substitute_function_type_base(s: &str, mapping: &[(String, String)]) -> Option<String> {
    let core = unwrap_function_type(s);
    let offset = core.as_ptr() as usize - s.as_ptr() as usize;
    let prefix = &s[..offset];
    let params_start = find_function_param_open_paren(core)?;
    let close = params_start + find_matching_paren(&core[params_start..])?;
    let arrow = close + 1 + find_top_level_arrow_index(&core[close + 1..])?;
    let receiver = if params_start > 0 {
        Some(core[..params_start].trim_end_matches('.').trim())
    } else {
        None
    };
    let params = split_top_level_args(&core[params_start + 1..close]);
    let ret = core[arrow + 2..].trim();
    let mut out = String::with_capacity(s.len());
    if prefix.contains("context") {
        out.push_str(&substitute_identifiers(prefix, mapping));
    } else {
        out.push_str(prefix);
    }
    if let Some(recv) = receiver {
        let recv = TypeExpr::parse(recv).substitute(mapping).format();
        // A function-typed receiver needs grouping: `((A) -> B).() -> C`.
        if has_top_level_arrow(&recv)
            && !(recv.starts_with('(') && find_matching_paren(&recv) == Some(recv.len() - 1))
        {
            out.push_str(&format!("({recv})"));
        } else {
            out.push_str(&recv);
        }
        out.push('.');
    }
    out.push('(');
    let params: Vec<String> = params
        .iter()
        .map(|p| match split_param_label(p) {
            Some((label, ty)) if !label.is_empty() => format!(
                "{label}: {}",
                TypeExpr::parse(ty).substitute(mapping).format()
            ),
            _ => TypeExpr::parse(p).substitute(mapping).format(),
        })
        .collect();
    out.push_str(&params.join(", "));
    out.push(')');
    out.push_str(" -> ");
    out.push_str(&TypeExpr::parse(ret).substitute(mapping).format());
    Some(out)
}

/// Byte offset of the `-` in the first top-level `->` (ignoring arrows inside `<...>` or
/// `(...)`).
fn find_top_level_arrow_index(s: &str) -> Option<usize> {
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut prev = '\0';
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev == '-' && depth_angle == 0 && depth_paren == 0 => return Some(i - 1),
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            _ => {}
        }
        prev = ch;
    }
    None
}

pub(crate) fn strip_variance(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("out ")
        .or_else(|| t.strip_prefix("in "))
        .unwrap_or(t)
        .trim()
}

pub(crate) fn split_top_level_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut start = 0usize;
    let mut prev = '\0';
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            ',' if depth_angle == 0 && depth_paren == 0 => {
                let piece = s[start..i].trim();
                if !piece.is_empty() {
                    out.push(piece.to_string());
                }
                start = i + 1;
            }
            _ => {}
        }
        prev = ch;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

pub(crate) fn find_matching_angle(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut prev = '\0';
    for (i, ch) in s[open_idx..].char_indices() {
        match ch {
            '<' => depth += 1,
            '>' if prev != '-' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open_idx + i);
                }
            }
            _ => {}
        }
        prev = ch;
    }
    None
}

fn has_top_level_arrow(s: &str) -> bool {
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut prev = '\0';
    for ch in s.chars() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev == '-' && depth_angle == 0 && depth_paren == 0 => return true,
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            _ => {}
        }
        prev = ch;
    }
    false
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_dots(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut start = 0usize;
    let mut prev = '\0';
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            '.' if depth_angle == 0 && depth_paren == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        prev = ch;
    }
    out.push(&s[start..]);
    out
}

/// Normalize Kotlin function types by stripping enclosing nullable/grouping parens,
/// leading annotations (`@Composable`, `@OptIn(...)`), and `suspend` / `noinline` / `crossinline` modifiers.
fn unwrap_function_type(raw: &str) -> &str {
    unwrap_function_type_impl(raw, true)
}

/// Like [`unwrap_function_type`] but keeps a leading `context(...)` clause intact so its
/// parameter types can be inspected (Kotlin 2.2 context-parameter function types).
fn unwrap_function_type_keep_context(raw: &str) -> &str {
    unwrap_function_type_impl(raw, false)
}

fn unwrap_function_type_impl(raw: &str, strip_context: bool) -> &str {
    let mut s = raw.trim();
    loop {
        let prev = s;
        if let Some(stripped) = s.strip_suffix('?') {
            s = stripped.trim();
        }
        // Strip leading `@Annotation` or `@Annotation(...)`
        while s.starts_with('@') {
            let rest = &s[1..];
            let mut end = 0usize;
            let bytes = rest.as_bytes();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || bytes[end] == b'.'
                    || bytes[end] == b':')
            {
                end += 1;
            }
            let after_name = &rest[end..];
            if after_name.starts_with('(') {
                if let Some(close) = find_matching_paren(after_name) {
                    s = after_name[close + 1..].trim_start();
                    continue;
                }
            }
            s = after_name.trim_start();
        }
        for kw in ["suspend", "noinline", "crossinline"] {
            if let Some(rest) = s.strip_prefix(kw) {
                if rest.starts_with(|c: char| c.is_whitespace() || c == '(' || c == '@') {
                    s = rest.trim_start();
                }
            }
        }
        // Strip a leading `context(A, B)` clause (Kotlin 2.2 context parameters).
        if strip_context {
            if let Some(rest) = s.strip_prefix("context") {
                let rest = rest.trim_start();
                if rest.starts_with('(') {
                    if let Some(close) = find_matching_paren(rest) {
                        s = rest[close + 1..].trim_start();
                    }
                }
            }
        }
        // Unwrap outer grouping parens `((Int, String) -> Unit)` -> `(Int, String) -> Unit`
        if s.starts_with('(') && find_matching_paren(s) == Some(s.len() - 1) {
            let inner = s[1..s.len() - 1].trim();
            if inner.contains("->") {
                s = inner;
            }
        }
        if s == prev {
            break;
        }
    }
    s
}

fn find_top_level_dot_paren(s: &str) -> Option<usize> {
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut prev = '\0';
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            '.' if depth_angle == 0 && depth_paren == 0 && bytes.get(i + 1) == Some(&b'(') => {
                return Some(i);
            }
            _ => {}
        }
        prev = ch;
    }
    None
}

fn find_function_param_open_paren(s: &str) -> Option<usize> {
    if !has_top_level_arrow(s) {
        return None;
    }
    if let Some(dp) = find_top_level_dot_paren(s) {
        return Some(dp + 1);
    }
    if s.starts_with('(') {
        return Some(0);
    }
    None
}

/// Split a Kotlin parameter `name: Type` at the top-level `:`. Returns `None` when the
/// parameter has no label (`Type` alone).
fn split_param_label(p: &str) -> Option<(&str, &str)> {
    let trimmed = p.trim();
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut prev = '\0';
    for (i, ch) in trimmed.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' if prev != '-' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            ':' if depth_angle == 0 && depth_paren == 0 => {
                return Some((trimmed[..i].trim(), trimmed[i + 1..].trim()));
            }
            _ => {}
        }
        prev = ch;
    }
    None
}

fn strip_param_label(p: &str) -> &str {
    split_param_label(p)
        .map(|(_, ty)| ty)
        .unwrap_or_else(|| p.trim())
}

/// Element type produced by iterating `recv`: a `Map` yields `Map.Entry<K, V>`, every other
/// container yields its first type argument.
fn collection_element(recv: &TypeExpr) -> Option<TypeExpr> {
    match recv.simple_base() {
        "Map" | "MutableMap" => {
            let key = recv.args.first()?;
            let value = recv.args.get(1)?;
            Some(TypeExpr {
                base: "Map.Entry".to_string(),
                args: vec![key.clone(), value.clone()],
                nullable: false,
                is_array: false,
                outer_args: Vec::new(),
            })
        }
        _ => recv.unwrap_element_type(),
    }
}

/// Apply standard Kotlin / Coroutines / Compose stdlib member type rules when transforming
/// a receiver type through a well-known method/property name.
pub fn infer_stdlib_step(recv: &TypeExpr, member: &str) -> Option<TypeExpr> {
    if recv.is_array {
        match member {
            "length" | "size" | "count" => return Some(TypeExpr::parse("Int")),
            "get" | "first" | "last" | "single" => return recv.unwrap_element_type(),
            // `Array<T>.asList()/toList()/filter()/map()` all produce a `List`, not an array.
            "asList" | "toList" | "filter" | "map" => {
                let elem = recv.unwrap_element_type()?;
                return Some(TypeExpr {
                    base: "List".to_string(),
                    args: vec![elem.format()],
                    nullable: false,
                    is_array: false,
                    outer_args: Vec::new(),
                });
            }
            "iterator" | "forEach" => return Some(recv.clone()),
            "isEmpty" | "isNotEmpty" | "contains" => return Some(TypeExpr::parse("Boolean")),
            "toString" => return Some(TypeExpr::parse("String")),
            "hashCode" => return Some(TypeExpr::parse("Int")),
            _ => {}
        }
    }
    match member {
        "value" => recv.unwrap_element_type(),
        "collectAsState" | "collectAsStateWithLifecycle" => {
            let elem = recv.unwrap_element_type()?;
            Some(TypeExpr {
                base: "State".to_string(),
                args: vec![elem.format()],
                nullable: false,
                is_array: false,
                outer_args: Vec::new(),
            })
        }
        "stateIn" | "asStateFlow" => {
            let elem = recv.unwrap_element_type()?;
            Some(TypeExpr {
                base: "StateFlow".to_string(),
                args: vec![elem.format()],
                nullable: false,
                is_array: false,
                outer_args: Vec::new(),
            })
        }
        "get" => recv.unwrap_element_type(),
        // Iterating a `Map` yields `Map.Entry<K, V>`, not its value type (`m.first().key`).
        "first" | "firstOrNull" | "last" | "lastOrNull" | "single" | "singleOrNull"
        | "elementAt" | "find" | "minOrNull" | "maxOrNull" => match recv.simple_base() {
            "Map" | "MutableMap" => {
                let key = recv.args.first()?;
                let value = recv.args.get(1)?;
                Some(TypeExpr {
                    base: "Map.Entry".to_string(),
                    args: vec![key.clone(), value.clone()],
                    nullable: false,
                    is_array: false,
                    outer_args: Vec::new(),
                })
            }
            _ => recv.unwrap_element_type(),
        },
        "filter" | "filterNotNull" | "distinct" | "sortedBy" | "sortedByDescending" | "take"
        | "drop" | "reversed" | "onEach" | "apply" | "also"
        // `map` is a stopgap pass-through: the element type is preserved instead of
        // collapsing to the unbound lambda result parameter `R` (#442).
        | "map" => Some(recv.clone()),
        // Container-changing transforms must change the container, not keep the receiver:
        // `Sequence<T>.toList()` is a `List<T>` and `List<T>.toSet()` is a `Set<T>` (#436).
        "toList" | "toMutableList" => Some(TypeExpr {
            base: "List".to_string(),
            args: vec![collection_element(recv)?.format()],
            nullable: false,
            is_array: false,
            outer_args: Vec::new(),
        }),
        "toSet" | "toMutableSet" => Some(TypeExpr {
            base: "Set".to_string(),
            args: vec![collection_element(recv)?.format()],
            nullable: false,
            is_array: false,
            outer_args: Vec::new(),
        }),
        "toString" => Some(TypeExpr::parse("String")),
        "size" | "length" | "count" | "hashCode" => Some(TypeExpr::parse("Int")),
        "isEmpty" | "isNotEmpty" | "contains" | "any" | "all" | "none" | "equals" => {
            Some(TypeExpr::parse("Boolean"))
        }
        "keys" => recv.args.first().map(|k| TypeExpr {
            base: "Set".to_string(),
            args: vec![k.clone()],
            nullable: false,
            is_array: false,
            outer_args: Vec::new(),
        }),
        "values" => recv.args.get(1).map(|v| TypeExpr {
            base: "Collection".to_string(),
            args: vec![v.clone()],
            nullable: false,
            is_array: false,
            outer_args: Vec::new(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod intersection_type_tests {
    use super::*;

    fn build_index(src: &str) -> (tempfile::TempDir, knav_index::WorkspaceIndex) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(root.join("app/src/main/kotlin/p/A.kt"), src).unwrap();
        let idx = knav_index::WorkspaceIndex::build(
            root,
            knav_index::BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        (tmp, idx)
    }

    fn line_col_of(source: &str, needle: &str) -> (u32, u32) {
        line_col_nth_of(source, needle, 0)
    }

    fn line_col_nth_of(source: &str, needle: &str, nth: usize) -> (u32, u32) {
        let byte = source.match_indices(needle).nth(nth).unwrap().0;
        let before = &source[..byte];
        (
            before.matches('\n').count() as u32,
            before.rsplit('\n').next().map_or(0, |l| l.len()) as u32,
        )
    }

    /// #266: `x: T & Any` with `where T : A & B` must resolve `x.a()` through the intersection
    /// upper bounds emitted as TypeRefs.
    #[test]
    fn intersection_upper_bounds_resolve_members() {
        let src = r#"package p
interface A { fun a() }
interface B
fun <T> f(x: T & Any) where T : A & B { x.a() }
"#;
        let (tmp, idx) = build_index(src);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "x.a()");
        match crate::resolve_at(&idx, fid, line, col + 2) {
            Some(crate::ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.A.a")
            }
            other => panic!("expected p.A.a through intersection bounds, got {other:?}"),
        }
    }

    /// #268: a lambda inside parentheses or a named argument must select the function-typed
    /// overload exactly like a trailing lambda.
    #[test]
    fn parenthesized_and_named_lambda_arguments_select_function_type_overload() {
        let src = r#"package p
fun run(callback: String) {}
fun run(callback: () -> Unit) {}
fun probe() {
    run({ })
    run(callback = { })
}
"#;
        let (tmp, idx) = build_index(src);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // Occurrence 0/1 are the declarations, 2/3 the call sites.
        for nth in [2usize, 3] {
            let (line, col) = line_col_nth_of(src, "run", nth);
            match crate::resolve_at(&idx, fid, line, col) {
                Some(crate::ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("() -> Unit"),
                    "run occurrence {nth} must bind the function-typed overload"
                ),
                other => panic!("expected run overload at occurrence {nth}, got {other:?}"),
            }
        }
    }

    /// #354: Java wildcard arguments are normalized to a lookup-able type: `? extends X` is
    /// `X` for reads, `? super X` and a bare `?` are `Any?`.
    #[test]
    fn java_wildcards_are_normalized() {
        assert_eq!(TypeExpr::parse("? extends Foo").base, "Foo");
        assert_eq!(
            TypeExpr::parse("List<? extends Foo>").args,
            vec!["Foo".to_string()]
        );
        assert_eq!(
            TypeExpr::parse("Map<String, ? super Foo>").args,
            vec!["String".to_string(), "Any?".to_string()]
        );
        assert_eq!(TypeExpr::parse("List<?>").args, vec!["Any?".to_string()]);
        assert_eq!(
            TypeExpr::parse("Box<out List<? extends Foo>>").args,
            vec!["out List<Foo>".to_string()]
        );
        // Kotlin nullability is not a wildcard.
        assert!(TypeExpr::parse("String?").nullable);
        assert_eq!(TypeExpr::parse("List<String?>?").args, vec!["String?".to_string()]);
    }

    /// #266: an intersection type must keep its full text for formatting while exposing the
    /// first component as the lookup base, so type resolution can succeed.
    #[test]
    fn intersection_type_expr_uses_first_component_as_lookup_base() {
        let t = TypeExpr::parse("T & Any");
        assert_eq!(t.simple_base(), "T");
        assert_eq!(t.format(), "T & Any");
        assert!(!t.nullable);

        let a = TypeExpr::parse("p.A & p.B");
        assert_eq!(a.simple_base(), "A");

        // `&` inside generic arguments or a function type is not a top-level intersection.
        let generics = TypeExpr::parse("Map<A & B, C>");
        assert_eq!(generics.simple_base(), "Map");
        assert_eq!(generics.args, vec!["A & B".to_string(), "C".to_string()]);
        let function = TypeExpr::parse("(A & B) -> C");
        assert!(function.base.contains("->"));
        assert_eq!(function.simple_base(), "(A & B) -> C");
    }
}

/// First component of a top-level Kotlin intersection type (`A & B`), ignoring `&` inside
/// generic arguments (`Map<A & B, C>`) or a function type (`(A & B) -> C`).
fn first_intersection_component(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut angle = 0i32;
    let mut paren = 0i32;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'<' => angle += 1,
            b'>' if angle > 0 && (i == 0 || bytes[i - 1] != b'-') => angle -= 1,
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'&' if angle == 0 && paren == 0 => return s[..i].trim_end(),
            _ => {}
        }
    }
    s.trim()
}

#[cfg(test)]
mod inference_regression_tests {
    use super::*;

    /// #403.1: a grouped function type must be substituted through its grouping parens.
    #[test]
    fn substitute_enters_grouped_function_type() {
        let t = TypeExpr::parse("((T) -> Unit)?");
        assert!(t.nullable, "parse keeps nullability: {t:?}");
        let s = t.substitute(&[("T".to_string(), "String".to_string())]);
        assert_eq!(s.format(), "((String) -> Unit)?");
    }

    /// #403.2: replacing an exact base must preserve the array suffix (`T[]` -> `String[]`).
    #[test]
    fn substitute_preserves_array_suffix() {
        let t = TypeExpr::parse("T[]");
        assert!(t.is_array);
        let s = t.substitute(&[("T".to_string(), "String".to_string())]);
        assert!(s.is_array, "array suffix lost: {s:?}");
        assert_eq!(s.format(), "String[]");
    }

    /// #403.3: a wildcard nested inside a wildcard bound is normalized recursively.
    #[test]
    fn nested_java_wildcards_are_normalized() {
        assert_eq!(
            TypeExpr::parse("List<? extends List<? extends Foo>>").args,
            vec!["List<Foo>".to_string()]
        );
        assert_eq!(
            TypeExpr::parse("Function<? extends (Int) -> String>").args,
            vec!["(Int) -> String".to_string()]
        );
    }

    /// #484: Java `.class` `Signature` fallbacks spell Kotlin lambdas as `FunctionN<...>`
    /// (N parameter types followed by the return type).
    #[test]
    fn function_n_spelling_exposes_params_and_return() {
        let t = TypeExpr::parse("kotlin.Function2<Int, String, Boolean>");
        assert_eq!(t.function_arity(), Some(2));
        assert_eq!(
            t.function_param_type(1).map(|p| p.format()),
            Some("String".to_string())
        );
        assert_eq!(
            t.function_return_type().map(|r| r.format()),
            Some("Boolean".to_string())
        );
        assert_eq!(t.function_param_type(2), None, "the 3rd arg is the return type");

        let short = TypeExpr::parse("Function1<String, Unit>");
        assert_eq!(short.function_arity(), Some(1));
        assert_eq!(
            short.function_param_type(0).map(|p| p.format()),
            Some("String".to_string())
        );
        assert_eq!(
            short.function_return_type().map(|r| r.format()),
            Some("Unit".to_string())
        );
    }

    /// #484: the JVM `FunctionN<...>` spelling and the Kotlin arrow spelling of the same
    /// function type must expose exactly the same arity, parameter and return types, so a
    /// resolver path can never depend on which library spelled the type.
    #[test]
    fn function_n_and_arrow_spellings_agree() {
        for (fn_n, arrow) in [
            ("kotlin.Function0<Unit>", "() -> Unit"),
            ("kotlin.Function1<String, Unit>", "(String) -> Unit"),
            ("kotlin.Function2<Int, String, Boolean>", "(Int, String) -> Boolean"),
            ("Function1<Int, Any>?", "((Int) -> Any)?"),
        ] {
            let a = TypeExpr::parse(fn_n);
            let b = TypeExpr::parse(arrow);
            assert_eq!(a.function_arity(), b.function_arity(), "{fn_n} vs {arrow}: arity");
            assert_eq!(
                a.function_return_type().map(|t| t.format()),
                b.function_return_type().map(|t| t.format()),
                "{fn_n} vs {arrow}: return type"
            );
            for i in 0..3 {
                assert_eq!(
                    a.function_param_type(i).map(|t| t.format()),
                    b.function_param_type(i).map(|t| t.format()),
                    "{fn_n} vs {arrow}: parameter {i}"
                );
            }
            assert_eq!(
                a.function_receiver_type().map(|t| t.format()),
                b.function_receiver_type().map(|t| t.format()),
                "{fn_n} vs {arrow}: receiver"
            );
        }
    }

    /// #403.4: iterating a `Map` yields `Map.Entry<K, V>`, not just the value type.
    #[test]
    fn map_iteration_yields_entry() {
        let map = TypeExpr::parse("Map<String, Int>");
        assert_eq!(
            infer_stdlib_step(&map, "first").unwrap().format(),
            "Map.Entry<String, Int>"
        );
        assert_eq!(infer_stdlib_step(&map, "get").unwrap().format(), "Int");
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("List<String>"), "first")
                .unwrap()
                .format(),
            "String"
        );
    }

    /// #436.1: container-changing transforms must change the container type.
    #[test]
    fn container_transforms_change_the_container() {
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("List<String>"), "toSet")
                .unwrap()
                .format(),
            "Set<String>"
        );
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("Sequence<Int>"), "toList")
                .unwrap()
                .format(),
            "List<Int>"
        );
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("String[]"), "toList")
                .unwrap()
                .format(),
            "List<String>"
        );
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("String[]"), "map")
                .unwrap()
                .format(),
            "List<String>"
        );
    }

    /// #442.4: `map` keeps the element type instead of collapsing to the unbound result
    /// parameter.
    #[test]
    fn map_keeps_element_type() {
        assert_eq!(
            infer_stdlib_step(&TypeExpr::parse("Flow<Boolean>"), "map")
                .unwrap()
                .format(),
            "Flow<Boolean>"
        );
    }
}
