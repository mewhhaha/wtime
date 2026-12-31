"""Random functions with many parameters and results that call each other,
directly and through a table, and use their parameters again behind the calls."""
TYPES = ["i32", "i64", "f32", "f64"]


def constant(rng, kind):
    value = rng.choice([0, 1, 2, 7, 100, 65536, rng.randrange(1 << 20)])
    return f"({kind}.const {value})"


def value(rng, kind, names, depth=2):
    """An expression. Floats stay whole and small, so that no result depends on rounding."""
    have = [n for n, k in names if k == kind]
    if depth == 0 or rng.random() < 0.4:
        return f"(local.get {rng.choice(have)})" if have and rng.random() < 0.85 else constant(rng, kind)
    if kind[0] == "f":
        return f"({kind}.{rng.choice(['add', 'sub', 'min', 'max'])} {value(rng, kind, names, depth - 1)} {value(rng, kind, names, depth - 1)})"
    op = rng.choice(["add", "sub", "mul", "xor", "and", "or"])
    return f"({kind}.{op} {value(rng, kind, names, depth - 1)} {value(rng, kind, names, depth - 1)})"


def module(rng, count):
    most = rng.choice([4, 9, 16, 40])
    types = [([rng.choice(TYPES) for _ in range(rng.randrange(most))],
              [rng.choice(TYPES) for _ in range(rng.randrange(most))]) for _ in range(count)]
    functions = []
    for i, (params, results) in enumerate(types):
        names = [(str(k), kind) for k, kind in enumerate(params)]
        local, body = [], []
        for _ in range(rng.randrange(1, 4) if i + 1 < count else 0):
            to = rng.randrange(i + 1, min(count, i + 4))
            args = " ".join(value(rng, kind, names) for kind in types[to][0])
            if rng.random() < 0.3:
                body.append(f"(call_indirect (type $t{to}) {args} (i32.const {to}))")
            else:
                body.append(f"(call $f{to} {args})")
            for kind in reversed(types[to][1]):
                if rng.random() < 0.2:
                    body.append("(drop)")
                elif rng.random() < 0.15 and any(k == kind for _, k in names):
                    body.append(f"(local.set {rng.choice([n for n, k in names if k == kind])})")
                else:
                    name = str(len(params) + len(local))
                    local.append(kind)
                    names.append((name, kind))
                    body.append(f"(local.set {name})")
            if rng.random() < 0.3:
                body.append(f"(if (i64.eqz {value(rng, 'i64', names)}) (then (return "
                            + " ".join(value(rng, kind, names) for kind in results) + ")))")
        body += [value(rng, kind, names) for kind in results]
        functions.append(f"(func $f{i} (type $t{i}) (local {' '.join(local)}) {' '.join(body)})")
    show = {"i32": "(i64.extend_i32_u)", "i64": "", "f32": "(f64.promote_f32) (i64.reinterpret_f64)", "f64": "(i64.reinterpret_f64)"}
    start = []
    for i, (params, results) in enumerate(types):
        for _ in range(2):
            start.append(f"(call $f{i} {' '.join(constant(rng, kind) for kind in params)})")
            start += [f"{show[kind]} (call $show)" for kind in reversed(results)]
    signatures = " ".join(f"(type $t{i} (func (param {' '.join(p)}) (result {' '.join(r)})))" for i, (p, r) in enumerate(types))
    return f"""(module {signatures}
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1)
      (table {count} funcref) (elem (i32.const 0) {' '.join(f'$f{i}' for i in range(count))})
      (func $show (param i64) (call $print (local.get 0)) (call $line))
      {' '.join(functions)}
      (func (export "_start") {' '.join(start)}))"""
