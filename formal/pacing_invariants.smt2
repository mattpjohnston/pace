; Formal verification of pace-core integer-ppm quota pacing laws (QF_NIA).
; Models the exact integer arithmetic in `crates/core/src/pacing.rs :: evaluate_pace`.
; Every check-sat negates a required property and MUST return `unsat`.
(set-logic QF_NIA)

(define-fun valid-inputs ((u Int) (e Int) (w Int)) Bool
  (and (<= 0 u) (<= u 1000000) (<= 0 e) (<= e 1000000) (>= w 1)))

; Integer remaining seconds matching remaining_secs(): w - ((e * w) / 1000000) when e < 1000000
(define-fun resets-secs ((e Int) (w Int)) Int
  (ite (>= e 1000000) 0 (- w (div (* e w) 1000000))))

; Exact integer floor ETA matching evaluate_pace(): min(div((1000000 - u) * e * w, u * 1000000), max(0, resets - 1))
(define-fun raw-eta ((u Int) (e Int) (w Int)) Int
  (div (* (* (- 1000000 u) e) w) (* u 1000000)))

(define-fun clamped-eta ((u Int) (e Int) (w Int)) Int
  (let ((r (resets-secs e w)))
    (let ((cap (ite (> r 0) (- r 1) 0)))
      (let ((raw (raw-eta u e w)))
        (ite (< raw cap) raw cap)))))

; Fixed warm-up duration in seconds matching pacing::warmup_secs_for_window.
(define-fun warmup-secs ((w Int)) Int
  (ite (>= w 2419200) 86400
    (ite (>= w 604800) 21600
      (ite (>= w 18000) 900
        (div w 20)))))

(define-fun in-warmup ((u Int) (e Int) (w Int)) Bool
  (and (< u 500000) (or (= e 0) (< (* e w) (* (warmup-secs w) 1000000)))))

(define-fun raw-overrun-bps ((u Int) (e Int)) Int
  (div (+ (* u 10000) (div e 2)) e))

(define-fun overrun-bps ((u Int) (e Int)) Int
  (let ((raw (raw-overrun-bps u e)))
    (ite (< raw 10001) 10001
      (ite (> raw 999900) 999900 raw))))

; Theorem 1: Integer partition completeness & mutual exclusion (Exhausted, OnPace, EarlyBurst, BurningHot).
(push)
(declare-const u1 Int)
(declare-const e1 Int)
(declare-const w1 Int)
(assert (valid-inputs u1 e1 w1))
(define-fun is-ex () Bool (>= u1 1000000))
(define-fun is-on () Bool (and (< u1 1000000) (<= u1 e1)))
(define-fun is-early () Bool (and (< u1 1000000) (> u1 e1) (in-warmup u1 e1 w1)))
(define-fun is-hot () Bool (and (< u1 1000000) (> u1 e1) (not (in-warmup u1 e1 w1))))
(assert (or
  (not (or is-ex is-on is-early is-hot))
  (and is-ex is-on)
  (and is-ex is-early)
  (and is-ex is-hot)
  (and is-on is-early)
  (and is-on is-hot)
  (and is-early is-hot)))
(check-sat)
(pop)

; Theorem 2: Whenever 0 < e < u < 1_000_000 and w >= 1 (including w == 1 and raw_eta < 1),
; resets_secs > 0, and clamped-eta is in [0, resets_secs - 1] (strictly before window reset).
(push)
(declare-const u2 Int)
(declare-const e2 Int)
(declare-const w2 Int)
(assert (valid-inputs u2 e2 w2))
(assert (> e2 0))
(assert (< e2 u2))
(assert (< u2 1000000))
(assert (not (and
  (>= (resets-secs e2 w2) 1)
  (>= (clamped-eta u2 e2 w2) 0)
  (< (clamped-eta u2 e2 w2) (resets-secs e2 w2)))))
(check-sat)
(pop)

; Theorem 3: At window start (e == 0, 0 < u < 1_000_000), u < 500_000 stays EarlyBurst
; and u >= 500_000 escalates to BurningHot with no fabricated multiplier/ETA while resets >= 1.
(push)
(declare-const u3 Int)
(declare-const w3 Int)
(assert (valid-inputs u3 0 w3))
(assert (> u3 0))
(assert (< u3 1000000))
(assert (not (and
  (>= (resets-secs 0 w3) 1)
  (= (in-warmup u3 0 w3) (< u3 500000)))))
(check-sat)
(pop)

; Theorem 4: Non-strict monotonicity under integer truncation — higher quota burn never increases ETA.
(push)
(declare-const ua Int)
(declare-const ub Int)
(declare-const e4 Int)
(declare-const w4 Int)
(assert (valid-inputs ua e4 w4))
(assert (valid-inputs ub e4 w4))
(assert (> e4 0))
(assert (< e4 ua))
(assert (< ua ub))
(assert (< ub 1000000))
(assert (> (clamped-eta ub e4 w4) (clamped-eta ua e4 w4)))
(check-sat)
(pop)

; Theorem 5: Under-pace headroom conservation — when u <= e and u < 1_000_000, 0 <= e - u <= 1_000_000.
(push)
(declare-const u5 Int)
(declare-const e5 Int)
(declare-const w5 Int)
(assert (valid-inputs u5 e5 w5))
(assert (< u5 1000000))
(assert (<= u5 e5))
(assert (not (and (>= (- e5 u5) 0) (<= (- e5 u5) 1000000))))
(check-sat)
(pop)

; Integer ratio matching Ratio::from_parts(num, den) for den >= 1 and 0 <= num.
(define-fun budget-ppm ((spent Int) (budget Int)) Int
  (ite (<= spent 0) 0
    (ite (>= spent budget) 1000000
      (let ((raw (div (* spent 1000000) budget)))
        (ite (< raw 1) 1
          (ite (> raw 999999) 999999 raw))))))

; Theorem 6: Budget ratio stays in [0, 1_000_000] with exact zero and exhaustion boundaries.
(push)
(declare-const s6 Int)
(declare-const b6 Int)
(assert (<= 0 s6))
(assert (<= s6 10000000000000))
(assert (<= 1 b6))
(assert (<= b6 10000000000000))
(assert (let ((r (budget-ppm s6 b6)))
  (not (and
    (<= 0 r)
    (<= r 1000000)
    (= (= r 1000000) (>= s6 b6))
    (= (= r 0) (= s6 0))))))
(check-sat)
(pop)

; Theorem 7: Budget ratio monotonicity - higher spend never lowers consumed ppm.
(push)
(declare-const sa Int)
(declare-const sb Int)
(declare-const b7 Int)
(assert (<= 0 sa))
(assert (<= sa sb))
(assert (<= sb 10000000000000))
(assert (<= 1 b7))
(assert (<= b7 10000000000000))
(assert (> (budget-ppm sa b7) (budget-ppm sb b7)))
(check-sat)
(pop)

; Theorem 8: Calendar elapsed window soundness - strictly elapsed < window keeps e in [0, 999_999]
; and resets-secs in [1, window].
(push)
(declare-const el8 Int)
(declare-const w8 Int)
(assert (>= w8 86400))
(assert (<= 0 el8))
(assert (< el8 w8))
(assert (let ((e (budget-ppm el8 w8)))
  (not (and
    (<= 0 e)
    (<= e 999999)
    (>= (resets-secs e w8) 1)
    (<= (resets-secs e w8) w8)))))
(check-sat)
(pop)

; Projected lockout matching WindowUrgencyKey primary for BurningHot.
(define-fun lockout-secs ((u Int) (e Int) (w Int)) Int
  (- (resets-secs e w) (clamped-eta u e w)))

; Theorem 9a: Projected lockout stays in [1, resets_secs] for 0 < e < u < 1_000_000, w >= 1.
(push)
(declare-const u9a Int)
(declare-const e9a Int)
(declare-const w9a Int)
(assert (valid-inputs u9a e9a w9a))
(assert (> e9a 0))
(assert (< e9a u9a))
(assert (< u9a 1000000))
(assert (let ((lo (lockout-secs u9a e9a w9a)) (r (resets-secs e9a w9a)))
  (not (and (>= lo 1) (<= lo r)))))
(check-sat)
(pop)

; Theorem 9b: Higher quota burn never decreases projected lockout at fixed (e, w).
(push)
(declare-const u9ba Int)
(declare-const u9bb Int)
(declare-const e9b Int)
(declare-const w9b Int)
(assert (valid-inputs u9ba e9b w9b))
(assert (valid-inputs u9bb e9b w9b))
(assert (> e9b 0))
(assert (< e9b u9ba))
(assert (< u9ba u9bb))
(assert (< u9bb 1000000))
(assert (< (lockout-secs u9bb e9b w9b) (lockout-secs u9ba e9b w9b)))
(check-sat)
(pop)

; Lexicographic strict ordering over WindowUrgencyKey (tier, hardness, freshness, primary, secondary, tertiary).
(define-fun rank-gt
  ((t1 Int) (h1 Int) (f1 Int) (p1 Int) (s1 Int) (q1 Int)
   (t2 Int) (h2 Int) (f2 Int) (p2 Int) (s2 Int) (q2 Int)) Bool
  (or (> t1 t2)
    (and (= t1 t2) (> h1 h2))
    (and (= t1 t2) (= h1 h2) (> f1 f2))
    (and (= t1 t2) (= h1 h2) (= f1 f2) (> p1 p2))
    (and (= t1 t2) (= h1 h2) (= f1 f2) (= p1 p2) (> s1 s2))
    (and (= t1 t2) (= h1 h2) (= f1 f2) (= p1 p2) (= s1 s2) (> q1 q2))))

; Theorem 10a: rank-gt is irreflexive, asymmetric, and transitive.
(push)
(declare-const t1 Int) (declare-const h1 Int) (declare-const f1 Int)
(declare-const p1 Int) (declare-const s1 Int) (declare-const q1 Int)
(declare-const t2 Int) (declare-const h2 Int) (declare-const f2 Int)
(declare-const p2 Int) (declare-const s2 Int) (declare-const q2 Int)
(declare-const t3 Int) (declare-const h3 Int) (declare-const f3 Int)
(declare-const p3 Int) (declare-const s3 Int) (declare-const q3 Int)
(assert (or
  (rank-gt t1 h1 f1 p1 s1 q1 t1 h1 f1 p1 s1 q1)
  (and (rank-gt t1 h1 f1 p1 s1 q1 t2 h2 f2 p2 s2 q2)
       (rank-gt t2 h2 f2 p2 s2 q2 t1 h1 f1 p1 s1 q1))
  (and (rank-gt t1 h1 f1 p1 s1 q1 t2 h2 f2 p2 s2 q2)
       (rank-gt t2 h2 f2 p2 s2 q2 t3 h3 f3 p3 s3 q3)
       (not (rank-gt t1 h1 f1 p1 s1 q1 t3 h3 f3 p3 s3 q3)))))
(check-sat)
(pop)

; Theorem 10b: Strict tier dominance (incl. idle 0 never outranking active OnPace/Unknown),
; plus hardness=1 > 0 within equal tier, and freshness=1 > 0 within equal (tier, hardness).
(push)
(declare-const ta Int) (declare-const tb Int)
(declare-const ha Int) (declare-const hb Int)
(declare-const fa Int) (declare-const fb Int)
(declare-const pa Int) (declare-const pb Int)
(declare-const sa Int) (declare-const sb Int)
(declare-const qa Int) (declare-const qb Int)
(assert (<= 0 ta)) (assert (<= ta 4))
(assert (<= 0 tb)) (assert (<= tb 4))
(assert (<= 0 ha)) (assert (<= ha 1))
(assert (<= 0 hb)) (assert (<= hb 1))
(assert (<= 0 fa)) (assert (<= fa 1))
(assert (<= 0 fb)) (assert (<= fb 1))
(assert (or
  (and (> ta tb) (not (rank-gt ta ha fa pa sa qa tb hb fb pb sb qb)))
  (and (= ta tb) (> ha hb) (not (rank-gt ta ha fa pa sa qa tb hb fb pb sb qb)))
  (and (= ta tb) (= ha hb) (> fa fb) (not (rank-gt ta ha fa pa sa qa tb hb fb pb sb qb)))))
(check-sat)
(pop)

; Theorem 11: Warm-up duration stays in [0, w/20] and warm-up does not re-engage as u or e increases.
(push)
(declare-const u11a Int)
(declare-const u11b Int)
(declare-const e11a Int)
(declare-const e11b Int)
(declare-const w11 Int)
(assert (valid-inputs u11a e11a w11))
(assert (valid-inputs u11b e11a w11))
(assert (valid-inputs u11a e11b w11))
(assert (or
  (< (warmup-secs w11) 0)
  (> (warmup-secs w11) (div w11 20))
  (and (< u11a u11b) (not (in-warmup u11a e11a w11)) (in-warmup u11b e11a w11))
  (and (< e11a e11b) (not (in-warmup u11a e11a w11)) (in-warmup u11a e11b w11))))
(check-sat)
(pop)

; Theorem 12a: raw-overrun-bps >= 10000 and clamped overrun-bps stays within [10001, 999900] for 0 < e < u < 1_000_000.
(push)
(declare-const u12a Int)
(declare-const e12a Int)
(declare-const w12a Int)
(assert (valid-inputs u12a e12a w12a))
(assert (> e12a 0))
(assert (< e12a u12a))
(assert (< u12a 1000000))
(assert (let ((raw (raw-overrun-bps u12a e12a)) (b (overrun-bps u12a e12a)))
  (not (and (>= raw 10000) (>= b 10001) (<= b 999900)))))
(check-sat)
(pop)

; Theorem 12b: overrun-bps is non-decreasing in u (fixed e) and non-increasing in e (fixed u).
(push)
(declare-const u12ba Int)
(declare-const u12bb Int)
(declare-const e12ba Int)
(declare-const e12bb Int)
(assert (<= 1 e12ba)) (assert (<= e12ba 1000000))
(assert (<= 1 e12bb)) (assert (<= e12bb 1000000))
(assert (<= 0 u12ba)) (assert (<= u12ba 999999))
(assert (<= 0 u12bb)) (assert (<= u12bb 999999))
(assert (or
  (and (< e12ba u12ba) (< u12ba u12bb) (< (overrun-bps u12bb e12ba) (overrun-bps u12ba e12ba)))
  (and (< e12ba e12bb) (< e12bb u12ba) (> (overrun-bps u12ba e12bb) (overrun-bps u12ba e12ba)))))
(check-sat)
(pop)

; Encodes WindowUrgencyKey (tier, primary, secondary, tertiary) matching urgency_key_with_freshness.
(define-fun key-tier ((u Int) (e Int) (w Int)) Int
  (ite (>= u 1000000) 4
    (ite (= u 0) 0
      (ite (<= u e) 2
        (ite (in-warmup u e w) 2 3)))))

(define-fun key-primary ((u Int) (e Int) (w Int)) Int
  (let ((t (key-tier u e w)))
    (ite (= t 4) (resets-secs e w)
      (ite (= t 0) 0
        (ite (= t 2) u
          (ite (= e 0) 0 (lockout-secs u e w)))))))

; Secondary uses a symbolic upper bound eta_cap > w so (- eta_cap eta) matches (u64::MAX - eta).
(define-fun key-secondary ((u Int) (e Int) (w Int)) Int
  (let ((t (key-tier u e w)))
    (ite (= t 4) u
      (ite (= t 0) 0
        (ite (= t 2)
          (ite (<= u e) (- 1000000 (- e u)) 1000000)
          (ite (= e 0) 0 (- (+ w 1) (clamped-eta u e w))))))))

(define-fun key-tertiary ((u Int) (e Int) (w Int)) Int
  (ite (= (key-tier u e w) 3) u 0))

; Theorem 13: Global WindowUrgencyKey is strictly increasing in u at fixed (e, w, hardness, freshness).
(push)
(declare-const u13a Int)
(declare-const u13b Int)
(declare-const e13 Int)
(declare-const w13 Int)
(declare-const h13 Int)
(declare-const f13 Int)
(assert (valid-inputs u13a e13 w13))
(assert (valid-inputs u13b e13 w13))
(assert (<= 0 h13)) (assert (<= h13 1))
(assert (<= 0 f13)) (assert (<= f13 1))
(assert (< u13a u13b))
(assert (not (rank-gt
  (key-tier u13b e13 w13) h13 f13 (key-primary u13b e13 w13) (key-secondary u13b e13 w13) (key-tertiary u13b e13 w13)
  (key-tier u13a e13 w13) h13 f13 (key-primary u13a e13 w13) (key-secondary u13a e13 w13) (key-tertiary u13a e13 w13))))
(check-sat)
(pop)

; Conservative sustainable burn rate matching pacing::sustainable_burn_rate.
(define-fun safe-unit-secs ((w Int) (r Int)) Int
  (ite (and (>= w 172800) (>= r 86400)) 86400 3600))

(define-fun eff-unit ((w Int) (r Int)) Int
  (let ((unit (safe-unit-secs w r)))
    (ite (< unit r) unit r)))

(define-fun safe-ppm ((u Int) (w Int) (r Int)) Int
  (div (* (- 1000000 u) (eff-unit w r)) r))

; Theorem 14: Sustainable burn rate bounds, conservation, and monotonicity in u and r (equal unit).
(push)
(declare-const u14a Int)
(declare-const u14b Int)
(declare-const w14 Int)
(declare-const r14a Int)
(declare-const r14b Int)
(assert (<= 0 u14a)) (assert (< u14a 1000000))
(assert (<= 0 u14b)) (assert (< u14b 1000000))
(assert (>= w14 1))
(assert (<= 1 r14a)) (assert (<= r14a w14))
(assert (<= 1 r14b)) (assert (<= r14b w14))
(assert (let ((sp (safe-ppm u14a w14 r14a)) (eu (eff-unit w14 r14a)))
  (or
    (< sp 0)
    (> sp (- 1000000 u14a))
    (> (* sp r14a) (* (- 1000000 u14a) eu))
    (and (< u14a u14b) (> (safe-ppm u14b w14 r14a) sp))
    (and (< r14a r14b)
         (= (safe-unit-secs w14 r14a) (safe-unit-secs w14 r14b))
         (> (safe-ppm u14a w14 r14b) (safe-ppm u14a w14 r14a))))))
(check-sat)
(pop)
