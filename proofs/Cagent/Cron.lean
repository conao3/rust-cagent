/-! Model of `CronExpression` in `src/cron/expression.rs`. -/

namespace Cagent.Cron

/-- `str::split` with a character separator. -/
def splitOn (sep : Char) : List Char → List (List Char)
  | [] => [[]]
  | c :: cs =>
    if c = sep then [] :: splitOn sep cs
    else match splitOn sep cs with
      | [] => [[c]]
      | part :: parts => (c :: part) :: parts

/-- `str::split_once` with a character separator. -/
def splitOnce (sep : Char) : List Char → Option (List Char × List Char)
  | [] => none
  | c :: cs =>
    if c = sep then some ([], cs)
    else (splitOnce sep cs).map fun (a, b) => (c :: a, b)

/-- `str::split_ascii_whitespace` -/
def words (s : List Char) : List (List Char) :=
  let blank (c : Char) : Bool := [9, 10, 12, 13, 32].contains c.toNat
  (splitOn ' ' (s.map fun c => if blank c then ' ' else c)).filter fun w => w ≠ []

def parseNumber (s : List Char) : Option Nat :=
  if s = [] || 4 < s.length || !s.all (fun c => 48 ≤ c.toNat && c.toNat ≤ 57) then none
  else some (s.foldl (fun n c => 10 * n + (c.toNat - 48)) 0)

/-- The values `low, low + step, ...` up to `high`. -/
def progression (low high step : Nat) : List Nat :=
  (List.range (high + 1)).filter fun v => low ≤ v && (v - low) % step = 0

/-- Lower bound, upper bound, and step of `*`, `a`, `a-b`, `*/step`, or `a-b/step`. -/
def parseRange (min max : Nat) (item : List Char) : Option (Nat × Nat × Nat) := do
  let (range, step) ← match splitOnce '/' item with
    | some (range, step) => (parseNumber step).map fun n => (range, some n)
    | none => some (item, none)
  if range = ['*'] then some (min, max, step.getD 1)
  else match splitOnce '-' range with
    | some (low, high) => do some (← parseNumber low, ← parseNumber high, step.getD 1)
    | none => if step.isNone then (parseNumber range).map fun n => (n, n, 1) else none

def select (min max : Nat) : Nat × Nat × Nat → Option (List Nat)
  | (low, high, step) =>
    if step = 0 || low < min || max < high || high < low then none
    else some (progression low high step)

def parseItem (min max : Nat) (item : List Char) : Option (List Nat) :=
  (parseRange min max item).bind (select min max)

structure Field where
  values : List Nat
  wildcard : Bool

def parseField (min max : Nat) (text : List Char) : Option Field := do
  let items ← (splitOn ',' text).mapM (parseItem min max)
  some ⟨items.flatten, text.head? = some '*'⟩

structure Expression where
  minute : Field
  hour : Field
  day : Field
  month : Field
  weekday : Field

def parse (text : List Char) : Option Expression :=
  match words text with
  | [minute, hour, day, month, weekday] => do
    some {
      minute := ← parseField 0 59 minute
      hour := ← parseField 0 23 hour
      day := ← parseField 1 31 day
      month := ← parseField 1 12 month
      weekday := ← parseField 0 7 weekday }
  | _ => none

structure Time where
  minute : Nat
  hour : Nat
  day : Nat
  month : Nat
  weekday : Nat

def Field.has (f : Field) (v : Nat) : Bool := f.values.contains v

def Expression.matchesDate (e : Expression) (t : Time) : Bool :=
  let day := e.day.has t.day
  let weekday := e.weekday.has t.weekday || (t.weekday = 0 && e.weekday.has 7)
  if e.day.wildcard || e.weekday.wildcard then day && weekday else day || weekday

def Expression.matches (e : Expression) (t : Time) : Bool :=
  e.minute.has t.minute && e.hour.has t.hour && e.month.has t.month && e.matchesDate t

theorem mem_progression {low high step v : Nat} :
    v ∈ progression low high step ↔ low ≤ v ∧ v ≤ high ∧ (v - low) % step = 0 := by
  simp only [progression, List.mem_filter, List.mem_range, Bool.and_eq_true, decide_eq_true_eq]
  omega

/-- An accepted item selects at least one value, and only values of the field. -/
theorem parseItem_sound {min max : Nat} {item : List Char} {values : List Nat}
    (h : parseItem min max item = some values) :
    values ≠ [] ∧ ∀ v ∈ values, min ≤ v ∧ v ≤ max := by
  obtain ⟨⟨low, high, step⟩, _, h⟩ := Option.bind_eq_some_iff.mp h
  simp only [select] at h
  split at h
  next => simp at h
  next bounds =>
    simp only [Bool.or_eq_true, decide_eq_true_eq, not_or] at bounds
    obtain rfl := Option.some.inj h
    constructor
    . exact List.ne_nil_of_mem (mem_progression.mpr ⟨Nat.le_refl low, by omega, by simp⟩)
    . intro v hv
      have := mem_progression.mp hv
      omega

theorem mapM_mem {α β : Type} {f : α → Option β} {xs : List α} {ys : List β}
    (h : xs.mapM f = some ys) : ∀ y ∈ ys, ∃ x ∈ xs, f x = some y := by
  induction xs generalizing ys with
  | nil => simp at h; subst h; simp
  | cons x xs ih =>
    simp only [List.mapM_cons, Option.bind_eq_bind, Option.bind_eq_some_iff] at h
    obtain ⟨y, hy, rest, hrest, h⟩ := h
    obtain rfl := Option.some.inj h
    intro z hz
    rcases List.mem_cons.mp hz with rfl | hz
    . exact ⟨x, List.mem_cons_self, hy⟩
    . obtain ⟨w, hw, e⟩ := ih hrest z hz
      exact ⟨w, List.mem_cons_of_mem _ hw, e⟩

/-- An accepted field selects only values of the field, so all of them are at most 59 and the
64-bit set in the implementation cannot overflow. -/
theorem parseField_sound {min max : Nat} {text : List Char} {field : Field}
    (h : parseField min max text = some field) : ∀ v ∈ field.values, min ≤ v ∧ v ≤ max := by
  simp only [parseField, Option.bind_eq_bind, Option.bind_eq_some_iff] at h
  obtain ⟨items, hitems, h⟩ := h
  obtain rfl := Option.some.inj h
  intro v hv
  obtain ⟨values, hvalues, hv⟩ := List.mem_flatten.mp hv
  obtain ⟨item, _, hitem⟩ := mapM_mem hitems values hvalues
  exact (parseItem_sound hitem).2 v hv

/-- `*` selects every value of the field. -/
theorem star_selects_all {min max v : Nat} (lo : min ≤ v) (hi : v ≤ max) :
    ∃ field, parseField min max ['*'] = some field ∧ field.wildcard ∧ field.has v := by
  refine ⟨⟨progression min max 1, true⟩, ?_, rfl, ?_⟩
  . have : ¬max < min := by omega
    simp [parseField, splitOn, parseItem, parseRange, select, splitOnce, this]
  . simp only [Field.has, List.contains_iff_mem]
    exact mem_progression.mpr ⟨lo, hi, Nat.mod_one _⟩

/-- When both day fields are restricted, either of them selects the date. -/
theorem restricted_days_are_alternatives {e : Expression} {t : Time}
    (day : e.day.wildcard = false) (weekday : e.weekday.wildcard = false)
    (h : e.day.has t.day ∨ e.weekday.has t.weekday) : e.matchesDate t := by
  rcases h with h | h <;> simp [Expression.matchesDate, day, weekday, h]

end Cagent.Cron
