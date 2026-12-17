namespace waot;

import aot.x64_asm;
import aot.a64_asm;
import aot.embedding_layout;

// Linux embedding code uses the kernel ABI directly.
fn embedding_x64_prefix(host: X64Asm&, object: EmbeddingObject&) {}
fn embedding_arm_prefix(host: A64Asm&, object: EmbeddingObject&) {}
