;; Sum escape times for a row of a Mandelbrot set. The final pixels
;; deliberately take different numbers of iterations.
(module
  (memory (export "memory") 1)
  (func (export "prepare") (param i32))
  (func (export "run") (param $width i32) (result i32)
    (local $i i32) (local $total i32) (local $it i32)
    (local $cy f32) (local $cx f32) (local $x f32) (local $y f32)
    (local $xx f32) (local $yy f32)
    (if (i32.eqz (local.get $width)) (then (return (i32.const 0))))
    (local.set $cy (f32.const 0.125))
    (loop $row
      (local.set $cx (f32.add (f32.mul (f32.convert_i32_u (local.get $i))
                                      (f32.const 0.00075)) (f32.const -2)))
      (local.set $it (i32.const 0))
      (local.set $x (f32.const 0))
      (local.set $y (f32.const 0))
      (block $done (result i32)
        (loop $step
          (local.set $xx (f32.mul (local.get $x) (local.get $x)))
          (local.set $yy (f32.mul (local.get $y) (local.get $y)))
          (if (f32.gt (f32.add (local.get $xx) (local.get $yy)) (f32.const 4))
            (then (br $done (local.get $it))))
          (local.set $y (f32.add (f32.mul (f32.add (local.get $x) (local.get $x))
                                           (local.get $y)) (local.get $cy)))
          (local.set $x (f32.add (f32.sub (local.get $xx) (local.get $yy)) (local.get $cx)))
          (br_if $step (i32.ne (local.tee $it (i32.add (local.get $it) (i32.const 1))) (i32.const 80))))
        (i32.const 80))
      local.get $total i32.add local.set $total
      (br_if $row (i32.ne (local.tee $i (i32.add (local.get $i) (i32.const 1))) (local.get $width))))
    (local.get $total)))
