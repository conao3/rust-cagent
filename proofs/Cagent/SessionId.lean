/-! Model of `validate_session_id` in `src/session/store.rs` and `ConversationKey::session_id`
in `src/telegram/mapping.rs`. -/

namespace Cagent.SessionId

/-- `char::is_control` -/
def isControl (c : Char) : Bool := c.toNat < 0x20 || (0x7F ≤ c.toNat && c.toNat < 0xA0)

/-- `char::is_whitespace` -/
def isWhitespace (c : Char) : Bool :=
  let n := c.toNat
  (9 ≤ n && n ≤ 13) || (0x2000 ≤ n && n ≤ 0x200A) ||
    [0x20, 0x85, 0xA0, 0x1680, 0x2028, 0x2029, 0x202F, 0x205F, 0x3000].contains n

def forbidden (c : Char) : Bool := c = '/' || c = '\\' || isControl c

def valid (id : List Char) : Bool :=
  id.any (fun c => !isWhitespace c) &&
  (id.map Char.utf8Size).sum ≤ 255 &&
  id ≠ ['.'] && id ≠ ['.', '.'] &&
  !id.any forbidden

/-- A valid ID names exactly one entry directly below the session root. -/
theorem valid_is_single_component {id : List Char} (h : valid id) :
    id ≠ [] ∧ id ≠ ['.'] ∧ id ≠ ['.', '.'] ∧ '/' ∉ id ∧ Char.ofNat 0 ∉ id := by
  simp only [valid, Bool.and_eq_true, decide_eq_true_eq, Bool.not_eq_true',
    List.any_eq_false] at h
  obtain ⟨⟨⟨⟨visible, _⟩, dot⟩, dots⟩, clean⟩ := h
  refine ⟨?_, dot, dots, fun m => clean _ m (by decide), fun m => clean _ m (by decide)⟩
  rintro rfl
  simp at visible

def digitChar (d : Nat) : Char := Char.ofNat (48 + d)

def digits (n : Nat) : List Char :=
  if n < 10 then [digitChar n] else digits (n / 10) ++ [digitChar (n % 10)]

def render : Int → List Char
  | .ofNat n => digits n
  | .negSucc n => '-' :: digits (n + 1)

/-- Messages outside a topic use topic 0. -/
def sessionId (chat topic : Int) : List Char := render chat ++ ':' :: render topic

def isDigit (c : Char) : Prop := ∃ d, d < 10 ∧ c = digitChar d

theorem digits_isDigit (n : Nat) : ∀ c ∈ digits n, isDigit c := by
  fun_induction digits n with
  | case1 n h => intro c hc; exact ⟨n, h, by simpa using hc⟩
  | case2 n h ih =>
    intro c hc
    rcases List.mem_append.mp hc with hc | hc
    . exact ih c hc
    . exact ⟨n % 10, Nat.mod_lt _ (by decide), by simpa using hc⟩

theorem digits_ne_nil (n : Nat) : digits n ≠ [] := by
  unfold digits; split <;> simp

theorem length_digits (k n : Nat) (h : n < 10 ^ (k + 1)) : (digits n).length ≤ k + 1 := by
  induction k generalizing n with
  | zero => unfold digits; simp at h; simp [h]
  | succ k ih =>
    unfold digits
    split
    next => simp
    next =>
      have := ih (n / 10) (Nat.div_lt_of_lt_mul (by rw [Nat.pow_succ] at h; omega))
      simp only [List.length_append, List.length_singleton]
      omega

def value (s : List Char) : Nat := s.foldl (fun n c => 10 * n + (c.toNat - 48)) 0

theorem digit_facts : ∀ d, d < 10 →
    (digitChar d).toNat - 48 = d ∧ digitChar d ≠ ':' ∧ digitChar d ≠ '-' ∧
    forbidden (digitChar d) = false ∧ isWhitespace (digitChar d) = false ∧
    (digitChar d).utf8Size = 1 := by decide

theorem value_digits (n : Nat) : value (digits n) = n := by
  fun_induction digits n with
  | case1 n h => simp [value, (digit_facts n h).1]
  | case2 n h ih =>
    have last := (digit_facts (n % 10) (Nat.mod_lt _ (by decide))).1
    simp only [value, List.foldl_append, List.foldl_cons, List.foldl_nil] at *
    rw [ih, last]
    omega

theorem digits_injective {a b : Nat} (h : digits a = digits b) : a = b := by
  rw [← value_digits a, h, value_digits]

theorem dash_not_mem_digits (n : Nat) : '-' ∉ digits n := by
  intro h
  obtain ⟨d, hd, e⟩ := digits_isDigit n _ h
  exact (digit_facts d hd).2.2.1 e.symm

theorem render_injective {a b : Int} (h : render a = render b) : a = b := by
  cases a <;> cases b <;> simp only [render] at h
  . rw [digits_injective h]
  next n m => exact absurd (h ▸ List.mem_cons_self) (dash_not_mem_digits n)
  next n m => exact absurd (h ▸ List.mem_cons_self) (dash_not_mem_digits m)
  next n m =>
    have := digits_injective (List.cons.inj h).2
    have : n = m := by omega
    rw [this]

theorem colon_not_mem_render (n : Int) : ':' ∉ render n := by
  have clean (m : Nat) : ':' ∉ digits m := by
    intro h
    obtain ⟨d, hd, e⟩ := digits_isDigit m _ h
    exact (digit_facts d hd).2.1 e.symm
  cases n with
  | ofNat m => exact clean m
  | negSucc m => simp [render, clean]

theorem split_at_colon {a b c d : List Char} (ha : ':' ∉ a) (hc : ':' ∉ c)
    (h : a ++ ':' :: b = c ++ ':' :: d) : a = c ∧ b = d := by
  induction a generalizing c with
  | nil =>
    cases c with
    | nil => simpa using h
    | cons x xs => simp at h; simp [← h.1] at hc
  | cons x xs ih =>
    cases c with
    | nil => simp at h; simp [h.1] at ha
    | cons y ys =>
      simp only [List.cons_append, List.cons.injEq] at h
      simp only [List.mem_cons, not_or] at ha hc
      have := ih ha.2 hc.2 h.2
      exact ⟨by rw [h.1, this.1], this.2⟩

/-- Different conversations never share a session. -/
theorem sessionId_injective {chat topic chat' topic' : Int}
    (h : sessionId chat topic = sessionId chat' topic') : chat = chat' ∧ topic = topic' := by
  have := split_at_colon (colon_not_mem_render _) (colon_not_mem_render _) h
  exact ⟨render_injective this.1, render_injective this.2⟩

theorem render_plain (n : Int) :
    ∀ c ∈ render n, forbidden c = false ∧ c.utf8Size = 1 := by
  have plain (m : Nat) : ∀ c ∈ digits m, forbidden c = false ∧ c.utf8Size = 1 := by
    intro c hc
    obtain ⟨d, hd, rfl⟩ := digits_isDigit m c hc
    exact ⟨(digit_facts d hd).2.2.2.1, (digit_facts d hd).2.2.2.2.2⟩
  cases n with
  | ofNat m => exact plain m
  | negSucc m =>
    intro c hc
    rcases List.mem_cons.mp hc with rfl | hc
    . decide
    . exact plain _ c hc

theorem length_render {n : Int} (lo : -(2 ^ 63) ≤ n) (hi : n < 2 ^ 63) :
    (render n).length ≤ 20 := by
  cases n with
  | ofNat m =>
    have := length_digits 18 m (by simp at hi; omega)
    simp only [render]
    omega
  | negSucc m =>
    have := length_digits 18 (m + 1) (by omega)
    simp only [render, List.length_cons]
    omega

theorem sum_utf8Size {s : List Char} (h : ∀ c ∈ s, c.utf8Size = 1) :
    (s.map Char.utf8Size).sum = s.length := by
  induction s with
  | nil => rfl
  | cons c cs ih =>
    simp only [List.map_cons, List.sum_cons, List.length_cons]
    rw [h c List.mem_cons_self, ih fun x hx => h x (List.mem_cons_of_mem _ hx)]
    omega

/-- Every conversation with 64-bit IDs gets a valid session ID. -/
theorem sessionId_valid {chat topic : Int} (hc : -(2 ^ 63) ≤ chat ∧ chat < 2 ^ 63)
    (ht : -(2 ^ 63) ≤ topic ∧ topic < 2 ^ 63) : valid (sessionId chat topic) := by
  have colon : ':' ∈ sessionId chat topic := by simp [sessionId]
  have plain : ∀ c ∈ sessionId chat topic, forbidden c = false ∧ c.utf8Size = 1 := by
    intro c h
    rcases List.mem_append.mp h with h | h
    . exact render_plain _ c h
    . rcases List.mem_cons.mp h with rfl | h
      . decide
      . exact render_plain _ c h
  have size := sum_utf8Size fun c h => (plain c h).2
  have len : (sessionId chat topic).length ≤ 41 := by
    have := length_render hc.1 hc.2
    have := length_render ht.1 ht.2
    simp only [sessionId, List.length_append, List.length_cons]
    omega
  simp only [valid, Bool.and_eq_true, decide_eq_true_eq, Bool.not_eq_true',
    List.any_eq_false, List.any_eq_true]
  refine ⟨⟨⟨⟨⟨':', colon, by decide⟩, by omega⟩, ?_⟩, ?_⟩, fun c h => by simp [(plain c h).1]⟩
  . intro e; rw [e] at colon; revert colon; decide
  . intro e; rw [e] at colon; revert colon; decide

end Cagent.SessionId
