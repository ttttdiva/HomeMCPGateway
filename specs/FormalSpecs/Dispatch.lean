/- GW-1: 1 回のツール要求は実行前だけ別実装へ移譲できる。
   プロセス障害で実行結果が不明な場合も再送しない。 -/
namespace Gateway.Dispatch

inductive State where
  | pending | dispatched | complete | uncertain | rejected
  deriving DecidableEq

inductive Event where
  | reject | native | worker | receive | disconnect
  deriving DecidableEq

def step (s : State) (e : Event) : State × Nat :=
  match s, e with
  | .pending, .reject => (.rejected, 0)
  | .pending, .native | .pending, .worker => (.dispatched, 1)
  | .pending, .disconnect => (.rejected, 0)
  | .dispatched, .receive => (.complete, 0)
  | .dispatched, .disconnect => (.uncertain, 0)
  | _, _ => (s, 0)

def starts (s : State) : List Event → Nat
  | [] => 0
  | e :: es => (step s e).2 + starts (step s e).1 es

theorem atMostOnce (es : List Event) (s : State) :
    starts s es ≤ if s = .pending then 1 else 0 := by
  induction es generalizing s with
  | nil => simp [starts]
  | cons e es ih =>
    have h := ih (step s e).1
    cases s <;> cases e <;> simp [starts, step] at h ⊢ <;> omega

theorem afterDisconnect (es : List Event) :
    starts (step .dispatched .disconnect).1 es = 0 := by
  simpa [step] using atMostOnce es .uncertain

theorem bothReachable :
    starts .pending [.worker, .receive] = 1 ∧
    starts .pending [.native, .receive] = 1 := by decide

end Gateway.Dispatch
