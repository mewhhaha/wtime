(module
  (type $f (func (param i32) (result i32)))
  (type $k (cont $f))
  (type $ready (func (result i32)))
  (type $bound (cont $ready))
  (tag $pause (result i32))
  (global $saved (mut (ref null $k)) (ref.null $k))
  (global $pending (mut (ref null $bound)) (ref.null $bound))

  (func $worker (type $f)
    (i32.add (local.get 0) (suspend $pause)))
  (elem declare func $worker)

  (func (export "park") (param i32)
    (block $handle (result (ref $k))
      (resume $k (on $pause $handle) (local.get 0) (cont.new $k (ref.func $worker)))
      unreachable)
    global.set $saved)

  (func (export "bind") (param i32)
    (global.set $pending (cont.bind $k $bound (local.get 0) (global.get $saved))))

  (func (export "finish") (result i32)
    (resume $bound (global.get $pending))))
