import Cagent
import Lean.Data.Json

/-! Prints test vectors computed by the models. `src/proof_vectors.rs` checks the Rust
implementation against them. -/

open Lean (Json toJson)

def str (s : List Char) : Json := toJson (String.ofList s)

def words (alphabet : List Char) : Nat → List (List Char)
  | 0 => [[]]
  | n + 1 => [] :: (alphabet.map fun c => (words alphabet n).map fun w => c :: w).flatten

def splitVectors : List Json :=
  let texts := (words ['a', '\n', '🚀'] 4).eraseDups ++
    ["first line\nsecond line\n\nlast", "漢字かな\n🧪🧪"].map String.toList
  (texts.map fun text =>
    [(⟨2, by decide⟩ : { n // 2 ≤ n }), ⟨3, by decide⟩, ⟨12, by decide⟩].map fun limit =>
      Json.mkObj [("limit", toJson limit.val), ("text", str text),
        ("chunks", toJson ((Cagent.Split.split limit.val limit.property text).map str))]).flatten

def sessionIdVectors : List Json :=
  let long (c : Char) (n : Nat) := String.ofList (List.replicate n c)
  ["", " ", "\t", "\u3000", "\u00a0 ", ".", "..", "...", ". ", "a", "-42:8", "a b", " a ", "a/b", "/",
    "a\\b", "a\nb", "a\x00", "\x7f", "\u0085", "a\u009f", "漢字", "🚀", long 'a' 255, long 'a' 256,
    long '字' 85, long '字' 86].map fun id =>
      Json.mkObj [("id", toJson id), ("valid", toJson (Cagent.SessionId.valid id.toList))]

def conversationVectors : List Json :=
  [(0, 0), (1, 0), (-1, 9), (10, 10), (-1001234567890, 42), (99, -7),
    (-(2 ^ 63), -(2 ^ 31)), (2 ^ 63 - 1, 2 ^ 31 - 1)].map fun ((chat, topic) : Int × Int) =>
      Json.mkObj [("chat", toJson chat), ("topic", toJson topic),
        ("id", str (Cagent.SessionId.sessionId chat topic))]

def fieldJson (f : Cagent.Cron.Field) : Json :=
  Json.mkObj [("values", toJson ((List.range 64).filter f.has)), ("wildcard", toJson f.wildcard)]

def cronTimes : List Cagent.Cron.Time :=
  [⟨0, 0, 1, 1, 0⟩, ⟨0, 0, 13, 1, 5⟩, ⟨0, 0, 13, 2, 1⟩, ⟨0, 0, 2, 3, 5⟩, ⟨0, 0, 2, 3, 1⟩,
    ⟨30, 9, 24, 12, 4⟩, ⟨59, 23, 31, 12, 6⟩, ⟨55, 17, 8, 6, 0⟩]

def cronVectors : List Json :=
  ["* * * * *", " */5\t9-17  * * 1-5 ", "0 0 13 * 5", "0 0 */2 * 5", "0 0 13 * *", "0 0 * * 7",
    "0 0 1-31/2 1,6,12 5-7", "1,10-20/5,59 0-23/6 31 2 0", "0-59/59 * * * *", "*,5 * * * *",
    "5,* * 13 * 5", "*/9999 * * * *", "007 * * * *", "0 0 1 1 0", "30 9 24 12 4", "0 0 13 * 0-7",
    "", "*", "* * * *", "* * * * * *", "60 * * * *", "* 24 * * *", "* * 0 * *", "* * 32 * *",
    "* * * 0 *", "* * * 13 *", "* * * * 8", "5-1 * * * *", "*/0 * * * *", "5/10 * * * *",
    "1-5/2/3 * * * *", "1-2-3 * * * *", "*-5 * * * *", "1, * * * *", ",1 * * * *", "+1 * * * *",
    "-1 * * * *", "1- * * * *", "** * * * *", "*/ * * * *", "/5 * * * *", "00000 * * * *",
    "* * * JAN *", "* * * * SUN", "@daily", "１ * * * *", "*\u00a0* * * * *"].map fun text =>
      match Cagent.Cron.parse text.toList with
      | none => Json.mkObj [("expression", toJson text), ("parsed", Json.null)]
      | some e => Json.mkObj [("expression", toJson text),
          ("parsed", toJson ([e.minute, e.hour, e.day, e.month, e.weekday].map fieldJson)),
          ("matches", toJson (cronTimes.map fun t => Json.mkObj [
            ("time", toJson [t.minute, t.hour, t.day, t.month, t.weekday]),
            ("matches", toJson (e.matches t))]))]

def section_ (name : String) (vectors : List Json) : String :=
  s!"\"{name}\": [\n" ++ ",\n".intercalate (vectors.map Json.compress) ++ "\n]"

def main : IO Unit :=
  IO.println ("{\n" ++ ",\n".intercalate [
    section_ "split" splitVectors,
    section_ "session_ids" sessionIdVectors,
    section_ "conversations" conversationVectors,
    section_ "cron" cronVectors] ++ "\n}")
