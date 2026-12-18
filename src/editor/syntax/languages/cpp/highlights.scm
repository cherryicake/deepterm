; Vendored C++ highlight query for the tree-sitter-cpp grammar.
;
; tree-sitter-cpp's own queries/highlights.scm only carries C++-specific rules
; and relies on `; inherits: c`, a tree-sitter CLI build-time directive that
; concatenates the C base query. The Rust `Query::new` used at runtime does not
; expand `inherits`, so compiling the crate constant alone silently dropped
; comments, strings, numbers, operators, preprocessor directives and almost all
; keywords. The C base section below mirrors ../c/highlights.scm; C++-specific
; rules are appended after it. Catch-alls come first because captures on the
; same node resolve in pattern order (later, more specific rules win).

; Variables
;----------

(identifier) @variable

; ALL_CAPS identifiers are constants/macros. Kept right after the catch-all so
; every specific rule below overrides it.
((identifier) @constant
 (#match? @constant "^[A-Z][A-Z\\d_]*$"))

; Fields / properties
(field_identifier) @property

; Types, namespaces, labels
(namespace_identifier) @namespace
(statement_identifier) @label
(type_identifier) @type
(primitive_type) @type
(sized_type_specifier) @type
(placeholder_type_specifier) @type
(auto) @type

; Keywords
;---------

[
  "alignas"
  "alignof"
  "and"
  "and_eq"
  "asm"
  "bitand"
  "bitor"
  "break"
  "case"
  "catch"
  "class"
  "co_await"
  "co_return"
  "co_yield"
  "compl"
  "concept"
  "const"
  "consteval"
  "constexpr"
  "constinit"
  "continue"
  "decltype"
  "default"
  "defined"
  "delete"
  "do"
  "else"
  "enum"
  "explicit"
  "extern"
  "final"
  "for"
  "friend"
  "goto"
  "if"
  "inline"
  "mutable"
  "namespace"
  "new"
  "noexcept"
  "noreturn"
  "not"
  "not_eq"
  "operator"
  "or"
  "or_eq"
  "override"
  "private"
  "protected"
  "public"
  "register"
  "requires"
  "restrict"
  "return"
  "sizeof"
  "static"
  "static_assert"
  "struct"
  "switch"
  "template"
  "thread_local"
  "throw"
  "try"
  "typedef"
  "typename"
  "union"
  "using"
  "virtual"
  "volatile"
  "while"
  "xor"
  "xor_eq"
  "__attribute"
  "__attribute__"
] @keyword

[
  "#define"
  "#elif"
  "#else"
  "#endif"
  "#if"
  "#ifdef"
  "#ifndef"
  "#include"
] @keyword
(preproc_directive) @keyword
(preproc_include path: (system_lib_string) @string)
(preproc_include path: (string_literal) @string)

; Literals
;---------

(string_literal) @string
(raw_string_literal) @string
(system_lib_string) @string
(char_literal) @character
(escape_sequence) @string.escape
(number_literal) @number
(true) @boolean
(false) @boolean
(null "nullptr" @constant)
"NULL" @constant
(this) @variable.special

(comment) @comment
((comment) @comment.doc
 (#match? @comment.doc "^(///|/\\*\\*)"))

; Operators & punctuation
;------------------------

[
  "+"
  "-"
  "*"
  "/"
  "%"
  "^"
  "&"
  "|"
  "~"
  "!"
  "="
  "<"
  ">"
  "?"
  ":"
  "++"
  "--"
  "+="
  "-="
  "*="
  "/="
  "%="
  "^="
  "&="
  "|="
  "<<="
  ">>="
  "=="
  "!="
  "<="
  ">="
  "<=>"
  "&&"
  "||"
  "<<"
  ">>"
  "->"
  "->*"
  ".*"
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
  "::"
  "..."
] @punctuation.delimiter

; Functions and methods
;----------------------

(call_expression
  function: (identifier) @function.call)
(call_expression
  function: (field_expression
    field: (field_identifier) @function.call))
(call_expression
  function: (qualified_identifier
    name: (identifier) @function.call))
(call_expression
  function: (qualified_identifier
    name: (template_function
      name: (identifier) @function.call)))
(call_expression
  function: (template_function
    name: (identifier) @function.call))

(function_declarator
  declarator: (identifier) @function)
(function_declarator
  declarator: (field_identifier) @function)
(function_declarator
  declarator: (qualified_identifier
    name: (identifier) @function))
(function_declarator
  declarator: (qualified_identifier
    name: (field_identifier) @function))
(function_declarator
  declarator: (qualified_identifier
    name: (template_function
      name: (identifier) @function)))
(function_declarator
  declarator: (template_function
    name: (identifier) @function))
(template_function
  name: (identifier) @function)
(template_method
  name: (field_identifier) @function)
(template_method
  name: (operator_name) @function)
(operator_name) @function
(destructor_name
  (identifier) @function)

; Preprocessor macros
;--------------------

(preproc_def
  name: (identifier) @constant)
(preproc_function_def
  name: (identifier) @function.macro)
(preproc_ifdef
  name: (identifier) @constant)
(preproc_elifdef
  name: (identifier) @constant)

; Other declarations
;-------------------

(enumerator
  name: (identifier) @constant)
(concept_definition
  name: (identifier) @type)
(attribute
  name: (identifier) @attribute)
(attribute
  prefix: (identifier) @attribute)
