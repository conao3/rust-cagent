/-! Model of `split_for_telegram` in `src/telegram/format.rs`. -/

namespace Cagent.Split

/-- UTF-16 code units of a character (`char::len_utf16`). -/
def width (c : Char) : Nat := if c.val ≤ 0xFFFF then 1 else 2

def units (s : List Char) : Nat := (s.map width).sum

/-- The longest prefix whose width is within the limit. -/
def fitting : Nat → List Char → List Char
  | _, [] => []
  | limit, c :: cs =>
    if width c ≤ limit then c :: fitting (limit - width c) cs else []

/-- The prefix that ends with the last newline, or `[]` without a newline. -/
def throughNewline : List Char → List Char
  | [] => []
  | c :: cs =>
    let rest := throughNewline cs
    if rest ≠ [] then c :: rest else if c = '\n' then [c] else []

def chunk (limit : Nat) (s : List Char) : List Char :=
  let fit := fitting limit s
  if fit = s then s
  else if throughNewline fit = [] then fit
  else throughNewline fit

theorem width_le_two (c : Char) : width c ≤ 2 := by
  unfold width; split <;> omega

theorem fitting_prefix (limit : Nat) (s : List Char) : fitting limit s <+: s := by
  induction s generalizing limit with
  | nil => simp [fitting]
  | cons c cs ih =>
    unfold fitting
    split
    next => exact List.cons_prefix_cons.mpr ⟨rfl, ih _⟩
    next => exact List.nil_prefix

theorem throughNewline_prefix (s : List Char) : throughNewline s <+: s := by
  induction s with
  | nil => simp [throughNewline]
  | cons c cs ih =>
    simp only [throughNewline]
    split
    next => exact List.cons_prefix_cons.mpr ⟨rfl, ih⟩
    next =>
      split
      next => exact List.cons_prefix_cons.mpr ⟨rfl, List.nil_prefix⟩
      next => exact List.nil_prefix

theorem units_fitting (limit : Nat) (s : List Char) : units (fitting limit s) ≤ limit := by
  induction s generalizing limit with
  | nil => simp [fitting, units]
  | cons c cs ih =>
    unfold fitting
    split
    next h =>
      have := ih (limit - width c)
      simp only [units, List.map_cons, List.sum_cons] at *
      omega
    next => simp [units]

theorem units_prefix {p s : List Char} (h : p <+: s) : units p ≤ units s := by
  obtain ⟨t, rfl⟩ := h
  simp [units]

theorem chunk_prefix (limit : Nat) (s : List Char) : chunk limit s <+: s := by
  simp only [chunk]
  split
  next => exact List.prefix_rfl
  next =>
    split
    next => exact fitting_prefix limit s
    next => exact (throughNewline_prefix _).trans (fitting_prefix limit s)

theorem units_chunk (limit : Nat) (s : List Char) : units (chunk limit s) ≤ limit := by
  have fit := units_fitting limit s
  simp only [chunk]
  split
  next h => rw [h] at fit; exact fit
  next =>
    split
    next => exact fit
    next => exact Nat.le_trans (units_prefix (throughNewline_prefix _)) fit

theorem chunk_ne_nil {limit : Nat} (hl : 2 ≤ limit) {s : List Char} (hs : s ≠ []) :
    chunk limit s ≠ [] := by
  have fit : fitting limit s ≠ [] := by
    cases s with
    | nil => exact absurd rfl hs
    | cons c cs =>
      have := width_le_two c
      have h : width c ≤ limit := by omega
      simp [fitting, h]
  simp only [chunk]
  split
  next => exact hs
  next =>
    split
    next => exact fit
    next h => exact h

/-- A limit of at least 2 fits every character, which makes each step consume input. -/
def split (limit : Nat) (hl : 2 ≤ limit) (s : List Char) : List (List Char) :=
  if _hs : s = [] then []
  else chunk limit s :: split limit hl (s.drop (chunk limit s).length)
termination_by s.length
decreasing_by
  have pos := List.length_pos_iff.mpr (chunk_ne_nil hl _hs)
  have := List.length_pos_iff.mpr _hs
  simp only [List.length_drop]
  omega

/-- No text is lost, duplicated, or reordered. -/
theorem split_flatten (limit : Nat) (hl : 2 ≤ limit) (s : List Char) :
    (split limit hl s).flatten = s := by
  fun_induction split limit hl s with
  | case1 => rfl
  | case2 s hs ih =>
    rw [List.flatten_cons, ih]
    exact List.prefix_iff_eq_append.mp (chunk_prefix limit s)

/-- Every chunk is non-empty and fits into one Telegram message. -/
theorem split_bounds (limit : Nat) (hl : 2 ≤ limit) (s : List Char) :
    ∀ c ∈ split limit hl s, c ≠ [] ∧ units c ≤ limit := by
  fun_induction split limit hl s with
  | case1 => simp
  | case2 s hs ih =>
    intro c hc
    rcases List.mem_cons.mp hc with rfl | hc
    . exact ⟨chunk_ne_nil hl hs, units_chunk limit s⟩
    . exact ih c hc

end Cagent.Split
