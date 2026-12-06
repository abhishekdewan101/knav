/// Lightweight structured representation of a Kotlin/Java type expression
/// such as `StateFlow<List<UserNewsResource>>?`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeExpr {
    /// Simple or qualified base name without `?` or `<...>` (e.g. `StateFlow`, `com.foo.Bar`)
    pub base: String,
    /// Top-level generic type arguments (e.g. `["List<UserNewsResource>"]`)
    pub args: Vec<String>,
    pub nullable: bool,
}

impl TypeExpr {
    pub fn parse(raw: &str) -> Self {
        let mut s = raw.trim();
        let nullable = s.ends_with('?');
        if nullable {
            s = s.trim_end_matches('?').trim();
        }
        // Handle Kotlin function types `(A) -> B` or `suspend (A) -> B` or `Receiver.(A) -> B`
        if s.starts_with('(') || has_top_level_arrow(s) {
            return Self {
                base: s.to_string(),
                args: Vec::new(),
                nullable,
            };
        }

        if let Some(lt) = s.find('<') {
            if let Some(gt) = find_matching_angle(s, lt) {
                let tail = s[gt + 1..].trim();
                let base = if tail.is_empty() {
                    s[..lt].trim().to_string()
                } else {
                    format!("{}{}", s[..lt].trim(), tail)
                };
                let inner = &s[lt + 1..gt];
                let args = split_top_level_args(inner);
                return Self {
                    base,
                    args,
                    nullable,
                };
            }
        }

        Self {
            base: s.to_string(),
            args: Vec::new(),
            nullable,
        }
    }

    pub fn simple_base(&self) -> &str {
        self.base.rsplit('.').next().unwrap_or(&self.base)
    }

    /// Format this `TypeExpr` back into canonical Kotlin syntax, preserving nested generic arguments.
    pub fn format(&self) -> String {
        let mut out = if self.args.is_empty() {
            self.base.clone()
        } else {
            format!("{}<{}>", self.base, self.args.join(", "))
        };
        if self.nullable {
            out.push('?');
        }
        out
    }

    /// Recursively substitute generic type parameters (e.g. `A -> Alpha`, `B -> Beta`)
    /// in both the base type and nested generic arguments (e.g. `List<B>` -> `List<Beta>`).
    pub fn substitute(&self, mapping: &[(String, String)]) -> TypeExpr {
        if mapping.is_empty() {
            return self.clone();
        }
        if self.args.is_empty() {
            if let Some((_, replacement)) = mapping.iter().find(|(k, _)| k == &self.base) {
                let mut repl = TypeExpr::parse(strip_variance(replacement));
                if self.nullable {
                    repl.nullable = true;
                }
                return repl;
            }
            return self.clone();
        }
        let new_args = self
            .args
            .iter()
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
            .collect();
        TypeExpr {
            base: self.base.clone(),
            args: new_args,
            nullable: self.nullable,
        }
    }

    /// Extract the element/value type argument for common container/reactive types:
    /// `List<T>`, `Set<T>`, `Flow<T>`, `StateFlow<T>`, `State<T>`, `MutableState<T>`, `Result<T>`, `Lazy<T>`, `Sequence<T>`, `Array<T>`.
    pub fn unwrap_element_type(&self) -> Option<TypeExpr> {
        let b = self.simple_base();
        match b {
            "List" | "MutableList" | "Set" | "MutableSet" | "Collection" | "Iterable"
            | "Sequence" | "Array" | "Flow" | "StateFlow" | "MutableStateFlow" | "SharedFlow"
            | "MutableSharedFlow" | "State" | "MutableState" | "LiveData" | "MutableLiveData"
            | "Result" | "Lazy" | "Optional" | "Channel" | "ReceiveChannel" | "Deferred"
            | "PagingData" => self.args.first().map(|a| TypeExpr::parse(strip_variance(a))),
            "Map" | "MutableMap" => self
                .args
                .get(1)
                .map(|a| TypeExpr::parse(strip_variance(a))),
            _ => None,
        }
    }

    /// For a Kotlin lambda/function type `(A, B) -> R`, count its parameters.
    pub fn function_arity(&self) -> Option<usize> {
        let s = self.base.trim();
        let start = s.find('(')?;
        let rest = &s[start..];
        let close = find_matching_paren(rest)?;
        let inside = rest[1..close].trim();
        if inside.is_empty() {
            Some(0)
        } else {
            Some(split_top_level_args(inside).len())
        }
    }

    /// For a Kotlin lambda/function type `(A, B) -> R`, extract parameter `idx`.
    pub fn function_param_type(&self, idx: usize) -> Option<TypeExpr> {
        let s = self.base.trim();
        if !s.starts_with('(') {
            return None;
        }
        let close = find_matching_paren(s)?;
        let inside = &s[1..close];
        let params = split_top_level_args(inside);
        let p = params.get(idx)?;
        // Strip optional parameter name `name: Type`
        let ty = p.split_once(':').map(|(_, t)| t.trim()).unwrap_or(p.trim());
        Some(TypeExpr::parse(ty))
    }

    /// For a Kotlin function type `Receiver.(A) -> R`, extract the receiver type.
    pub fn function_receiver_type(&self) -> Option<TypeExpr> {
        let s = self.base.trim();
        let dot_paren = s.find(".(")?;
        Some(TypeExpr::parse(&s[..dot_paren]))
    }
}

fn strip_variance(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("out ")
        .or_else(|| t.strip_prefix("in "))
        .unwrap_or(t)
        .trim()
}

fn split_top_level_args(s: &str) -> Vec<String> {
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

fn find_matching_angle(s: &str, open_idx: usize) -> Option<usize> {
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

/// Apply standard Kotlin / Coroutines / Compose stdlib member type rules when transforming
/// a receiver type through a well-known method/property name.
pub fn infer_stdlib_step(recv: &TypeExpr, member: &str) -> Option<TypeExpr> {
    match member {
        "value" => recv.unwrap_element_type(),
        "collectAsState" | "collectAsStateWithLifecycle" => {
            let elem = recv.unwrap_element_type()?;
            Some(TypeExpr {
                base: "State".to_string(),
                args: vec![elem.format()],
                nullable: false,
            })
        }
        "stateIn" | "asStateFlow" => {
            let elem = recv.unwrap_element_type()?;
            Some(TypeExpr {
                base: "StateFlow".to_string(),
                args: vec![elem.format()],
                nullable: false,
            })
        }
        "first" | "firstOrNull" | "last" | "lastOrNull" | "single" | "singleOrNull" | "get"
        | "elementAt" | "find" | "minOrNull" | "maxOrNull" => recv.unwrap_element_type(),
        "filter" | "filterNotNull" | "distinct" | "sortedBy" | "sortedByDescending" | "take"
        | "drop" | "reversed" | "toList" | "toMutableList" | "toSet" | "onEach" | "apply"
        | "also" => Some(recv.clone()),
        "toString" => Some(TypeExpr::parse("String")),
        "size" | "length" | "count" | "hashCode" => Some(TypeExpr::parse("Int")),
        "isEmpty" | "isNotEmpty" | "contains" | "any" | "all" | "none" | "equals" => {
            Some(TypeExpr::parse("Boolean"))
        }
        "keys" => recv.args.first().map(|k| TypeExpr {
            base: "Set".to_string(),
            args: vec![k.clone()],
            nullable: false,
        }),
        "values" => recv.args.get(1).map(|v| TypeExpr {
            base: "Collection".to_string(),
            args: vec![v.clone()],
            nullable: false,
        }),
        _ => None,
    }
}
