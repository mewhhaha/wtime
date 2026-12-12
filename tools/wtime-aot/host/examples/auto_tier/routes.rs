//! Exercise the Gdev route kernel in its original game module. Host calls
//! are deliberately unavailable. The workload uses eight fixed queries.
use super::native::Guest;

fn packet(guest: &mut Guest, words: &[f32]) -> Result<u64, String> {
    guest.invoke(b"squid:reset", 0)?;
    let size = 4 + std::mem::size_of_val(words);
    let addr = guest.invoke(b"squid:allocate", size as u64)? as usize;
    if addr == 0 {
        return Err("packet allocation failed".into());
    }
    let data = guest
        .memory()?
        .get_mut(addr..)
        .and_then(|b| b.get_mut(..size))
        .ok_or("invalid packet address")?;
    data[..4].copy_from_slice(&(words.len() as u32).to_le_bytes());
    for (dst, word) in data[4..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *dst = word.to_le_bytes();
    }
    Ok(addr as u64)
}

fn finish(guest: &mut Guest) -> Result<(), String> {
    if guest.invoke(b"squid:finish_invocation", 0)? != 0 {
        return Err("guest leaked a packet".into());
    }
    Ok(())
}

pub fn prepare(guest: &mut Guest) -> Result<(), String> {
    // Protocol 2, radius 10, one box covering [-1, 1] x [-2, 2].
    let addr = packet(guest, &[2., 10., 1., 0., -1., 1., -2., 2.])?;
    guest.invoke(b"squid:kernel_ctx:plan_routes", addr)?;
    finish(guest)
}

pub fn run(guest: &mut Guest) -> Result<u64, String> {
    let addr = packet(
        guest,
        &[
            -5., 0., 5., 0., 5., 0., -5., 0., -5., -1., 5., 1., 5., 1., -5., -1., 0., -5., 0., 5.,
            0., 5., 0., -5., 1., -5., -1., 5., -1., 5., 1., -5.,
        ],
    )?;
    let result = guest.invoke(b"plan_routes", addr)? as usize;
    let data = guest
        .memory()?
        .get(result..)
        .ok_or("invalid output address")?;
    let len =
        u32::from_le_bytes(data.get(..4).ok_or("missing length")?.try_into().unwrap()) as usize;
    let words = data[4..].get(..len * 4).ok_or("truncated routes")?;
    if len < 8 * 6 {
        return Err("missing routes".into());
    }
    let hash = words.as_chunks::<4>().0.iter().fold(0u64, |h, word| {
        h.rotate_left(7) ^ u32::from_le_bytes(*word) as u64
    });
    finish(guest)?;
    Ok(hash)
}
