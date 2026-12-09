; Formal verification of pace-core quota pacing laws (QF_NRA).
; Every check-sat below negates a required safety/soundness theorem and MUST return `unsat`.
(set-logic QF_NRA)

; Helper predicates matching crates/core/src/pacing.rs :: evaluate_pace
(define-fun valid-inputs ((u Real) (e Real)) Bool
  (and (<= 0.0 u) (<= u 1.0) (<= 0.0 e) (<= e 1.0)))

(define-fun is-exhausted ((u Real) (e Real)) Bool
  (>= u 1.0))

(define-fun is-on-pace ((u Real) (e Real)) Bool
  (and (< u 1.0) (<= u e)))

(define-fun is-burning-hot ((u Real) (e Real)) Bool
  (and (< u 1.0) (> u e)))

(define-fun eta ((u Real) (e Real) (w Real)) Real
  (* (/ (- 1.0 u) (/ u e)) w))

; Theorem 1: Safety — when used <= elapsed and used < 1, status MUST be OnPace (never BurningHot or Exhausted).
(push)
(declare-const u1 Real)
(declare-const e1 Real)
(assert (valid-inputs u1 e1))
(assert (< u1 1.0))
(assert (<= u1 e1))
(assert (not (is-on-pace u1 e1)))
(check-sat)
(pop)

; Theorem 2: Exhaustion Soundness — when 0 < elapsed < used < 1 and window > 0,
; projected exhaustion ETA is strictly positive and strictly before window reset.
(push)
(declare-const u2 Real)
(declare-const e2 Real)
(declare-const w2 Real)
(assert (< 0.0 e2))
(assert (< e2 u2))
(assert (< u2 1.0))
(assert (> w2 0.0))
(assert (not (and
  (> (eta u2 e2 w2) 0.0)
  (< (eta u2 e2 w2) (* (- 1.0 e2) w2)))))
(check-sat)
(pop)

; Theorem 3a: Partition Completeness — every valid (u, e) falls into at least one state.
(push)
(declare-const u3 Real)
(declare-const e3 Real)
(assert (valid-inputs u3 e3))
(assert (not (or (is-exhausted u3 e3) (is-on-pace u3 e3) (is-burning-hot u3 e3))))
(check-sat)
(pop)

; Theorem 3b: Mutual Exclusion — no valid (u, e) can satisfy more than one state.
(push)
(declare-const u4 Real)
(declare-const e4 Real)
(assert (valid-inputs u4 e4))
(assert (or
  (and (is-exhausted u4 e4) (is-on-pace u4 e4))
  (and (is-exhausted u4 e4) (is-burning-hot u4 e4))
  (and (is-on-pace u4 e4) (is-burning-hot u4 e4))))
(check-sat)
(pop)

; Theorem 4: Monotonicity — higher quota burn strictly decreases remaining ETA.
(push)
(declare-const ua Real)
(declare-const ub Real)
(declare-const em Real)
(declare-const wm Real)
(assert (< 0.0 em))
(assert (< em ua))
(assert (< ua ub))
(assert (< ub 1.0))
(assert (> wm 0.0))
(assert (not (< (eta ub em wm) (eta ua em wm))))
(check-sat)
(pop)
