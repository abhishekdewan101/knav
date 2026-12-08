; Upgraded Kotlin, Jetpack Compose & Android Tree-sitter highlights for Zed
; Fixes Neovim capture mismatches in upstream zed-extensions/kotlin (@parameter, @float,
; @character, @include, @variable.builtin, @none) and restores Compose/Android idioms
; (PascalCase receivers, SCREAMING_SNAKE_CASE constants, named arguments, `by`/`where`,
; string interpolation, callable refs, and targeted `return`/`constructor` captures).

; Identifiers
(simple_identifier) @variable

; SCREAMING_SNAKE_CASE constants (`TAG`, `MAX_RETRY`, `MATCH_PARENT`, `IO`)
((simple_identifier) @constant
  (#match? @constant "^[A-Z][A-Z0-9_]+$"))

; `it` and `field` special identifiers (orange/distinct in Zed themes via @variable.special)
((simple_identifier) @variable.special
  (#any-of? @variable.special "it" "field"))

; `this` and `super`
(this_expression) @variable.special
(super_expression) @variable.special

; Properties (primary ctor `val`/`var`, class body, top-level, and `const val`)
; NOTE: order matters - the `binding_pattern_kind` rule must come AFTER the plain
; parameter rule so `val`/`var` constructor params are captured as @property.
(class_parameter
  (simple_identifier) @variable.parameter)

(class_parameter
  (binding_pattern_kind)
  (simple_identifier) @property)

(class_body
  (property_declaration
    (variable_declaration
      (simple_identifier) @property)))

(source_file
  (property_declaration
    (variable_declaration
      (simple_identifier) @property)))

(property_declaration
  (modifiers
    (property_modifier) @_const_mod)
  (variable_declaration
    (simple_identifier) @constant)
  (#eq? @_const_mod "const"))

; PascalCase navigation receivers (`Modifier.padding`, `MaterialTheme.colorScheme`, `Color.White`, `R.string.app_name`, `Log.d`)
(navigation_expression
  (simple_identifier) @type
  (#match? @type "^[A-Z]"))

; Member property accesses (`a.b.c`)
(_
  (navigation_suffix
    (simple_identifier) @property))

; SCREAMING_SNAKE_CASE member constants (`Dispatchers.IO`, `Build.VERSION`, `Intent.ACTION_VIEW`)
(_
  (navigation_suffix
    ((simple_identifier) @constant
      (#match? @constant "^[A-Z][A-Z0-9_]+$"))))

(enum_entry
  (simple_identifier) @constant)

; Types & type parameters
(type_identifier) @type

(type_parameter
  (type_identifier) @type)

((type_identifier) @type.builtin
  (#any-of? @type.builtin
    "Any" "Unit" "Nothing" "Byte" "Short" "Int" "Long" "UByte" "UShort" "UInt" "ULong" "Float"
    "Double" "Boolean" "Char" "String" "CharSequence" "Array" "ByteArray" "ShortArray" "IntArray"
    "LongArray" "UByteArray" "UShortArray" "UIntArray" "ULongArray" "FloatArray" "DoubleArray"
    "BooleanArray" "CharArray" "Map" "Set" "List" "Collection" "Iterable" "Sequence" "Pair"
    "Triple" "Result" "EmptyMap" "EmptySet" "EmptyList" "MutableMap" "MutableSet" "MutableList"
    "MutableCollection" "MutableIterable"))

(package_header
  .
  (identifier)) @namespace

(import_header
  "import" @keyword)

(import_alias
  "as" @keyword)

(label) @label

; Declarations
(function_declaration
  (simple_identifier) @function)

(getter
  "get" @keyword)

(setter
  "set" @keyword)

(secondary_constructor
  "constructor" @keyword)

(constructor_invocation
  (user_type
    (type_identifier) @constructor))

(anonymous_initializer
  "init" @keyword)

; Function, setter, and lambda parameters (Zed uses `@variable.parameter`, NOT `@parameter`)
(parameter
  (simple_identifier) @variable.parameter)

(parameter_with_optional_type
  (simple_identifier) @variable.parameter)

(lambda_literal
  (lambda_parameters
    (variable_declaration
      (simple_identifier) @variable.parameter)))

; Named arguments in calls, constructors & Compose (`modifier =`, `text =`, `onClick =`)
(value_argument
  (simple_identifier) @variable.parameter
  "=")

; Function & method calls
(call_expression
  (simple_identifier) @function)

; PascalCase calls (constructors & `@Composable` calls like `Text(...)`, `Column(...)`, `Scaffold(...)`)
(call_expression
  (simple_identifier) @constructor
  (#match? @constructor "^[A-Z]"))

(call_expression
  (navigation_expression
    (navigation_suffix
      (simple_identifier) @function)))

(callable_reference
  (simple_identifier) @function)

(call_expression
  (simple_identifier) @function.builtin
  (#any-of? @function.builtin
    "arrayOf" "arrayOfNulls" "byteArrayOf" "shortArrayOf" "intArrayOf" "longArrayOf" "ubyteArrayOf"
    "ushortArrayOf" "uintArrayOf" "ulongArrayOf" "floatArrayOf" "doubleArrayOf" "booleanArrayOf"
    "charArrayOf" "emptyArray" "mapOf" "setOf" "listOf" "emptyMap" "emptySet" "emptyList"
    "mutableMapOf" "mutableSetOf" "mutableListOf" "print" "println" "error" "TODO" "run"
    "runCatching" "repeat" "lazy" "lazyOf" "enumValues" "enumValueOf" "assert" "check"
    "checkNotNull" "require" "requireNotNull" "with" "suspend" "synchronized"))

; Comments & KDoc
[
  (line_comment)
  (multiline_comment)
  (shebang_line)
] @comment

((multiline_comment) @comment.doc
  (#match? @comment.doc "^/\\*\\*"))

; Literals (Zed uses `@number` for floats and `@string.special` for chars)
[
  (real_literal)
  (integer_literal)
  (long_literal)
  (hex_literal)
  (bin_literal)
  (unsigned_literal)
] @number

[
  (null_literal)
  (boolean_literal)
] @boolean

(character_literal) @string.special

(string_literal) @string

(character_escape_seq) @string.escape

; Regex literals
(call_expression
  (navigation_expression
    (string_literal) @string.regex
    (navigation_suffix
      ((simple_identifier) @_function
        (#eq? @_function "toRegex")))))

(call_expression
  ((simple_identifier) @_function
    (#eq? @_function "Regex"))
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal) @string.regex))))

(call_expression
  (navigation_expression
    ((simple_identifier) @_class
      (#eq? @_class "Regex"))
    (navigation_suffix
      ((simple_identifier) @_function
        (#eq? @_function "fromLiteral"))))
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal) @string.regex))))

; Keywords
(type_alias
  "typealias" @keyword)

[
  (class_modifier)
  (member_modifier)
  (function_modifier)
  (property_modifier)
  (platform_modifier)
  (variance_modifier)
  (parameter_modifier)
  (visibility_modifier)
  (reification_modifier)
  (inheritance_modifier)
] @keyword

[
  "if"
  "else"
  "when"
  "for"
  "while"
  "do"
  "try"
  "catch"
  "finally"
  "val"
  "var"
  "by"
  "where"
  "enum"
  "class"
  "object"
  "interface"
  "companion"
  "package"
  "import"
] @keyword

"fun" @keyword.function

; Target only jump keywords (NOT the entire returned/thrown expression)
[
  "return"
  "return@"
  "throw"
  "break"
  "break@"
  "continue"
  "continue@"
] @keyword.return

; Annotations (`@Composable`, `@Preview`, `@Inject`, `@file:OptIn(...)`)
(annotation
  "@" @attribute
  (use_site_target)? @attribute)

(annotation
  (user_type
    (type_identifier) @attribute))

(annotation
  (constructor_invocation
    (user_type
      (type_identifier) @attribute)))

(file_annotation
  "@" @attribute
  "file" @attribute
  ":" @attribute)

(file_annotation
  (user_type
    (type_identifier) @attribute))

(file_annotation
  (constructor_invocation
    (user_type
      (type_identifier) @attribute)))

; Operators & Punctuation
[
  "!"
  "!="
  "!=="
  "="
  "=="
  "==="
  ">"
  ">="
  "<"
  "<="
  "||"
  "&&"
  "+"
  "++"
  "+="
  "-"
  "--"
  "-="
  "*"
  "*="
  "/"
  "/="
  "%"
  "%="
  "?."
  "?:"
  "!!"
  "is"
  "in"
  "as"
  "as?"
  ".."
  "->"
] @operator

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  "."
  ","
  ";"
  ":"
  "::"
] @punctuation.delimiter

; String interpolation (`$name` and `${expr}` — preserve inner syntax highlighting)
(string_literal
  (interpolation_identifier_start) @punctuation.special
  (interpolated_identifier) @variable)

(string_literal
  (interpolation_expression_start) @punctuation.special
  (interpolation_expression_end) @punctuation.special)
