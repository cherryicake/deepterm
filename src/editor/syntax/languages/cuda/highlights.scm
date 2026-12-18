; CUDA-specific rules. Appended after ../cpp/highlights.scm because the
; tree-sitter-cuda grammar is a superset of the C++ grammar (upstream's own
; query likewise only contains these additions and declares `inherits: cpp`,
; which the Rust runtime does not expand).

; Execution-space / memory-space and launch modifiers
[
  "__global__"
  "__device__"
  "__host__"
  "__shared__"
  "__constant__"
  "__managed__"
  "__forceinline__"
  "__noinline__"
  "__launch_bounds__"
  "__grid_constant__"
  "__local__"
  "__tile__"
  "__tile_global__"
] @keyword.modifier

; Kernel launch configuration: kernel<<<grid, block, shared, stream>>>()
[
  "<<<"
  ">>>"
] @punctuation.bracket

; CUDA built-in index/size variables.
((identifier) @variable.special
 (#match? @variable.special "^(threadIdx|blockIdx|blockDim|gridDim|warpSize)$"))

; CUDA runtime API (cudaMalloc, ...) and device intrinsics (__syncthreads, ...).
((identifier) @function.builtin
 (#match? @function.builtin "^(__[a-z_].*|cuda[A-Z].*)$"))
