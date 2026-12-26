import re
import unittest
from pathlib import Path

from abi_layout import breaks, layout

BINDINGS = Path(__file__).resolve().parents[2] / "crates/mfdk-c/src/bindings.rs"

BASE = """pub const MFDK_ABI_MINOR: u32 = 1;
pub const MFDK_OK: u32 = 0;
pub type mfdk_kind = u32;
#[repr(C)]
pub struct mfdk_x {
    pub struct_size: u32,
    pub flag: bool,
}
const _: () = {
    ["Size of mfdk_x"][::std::mem::size_of::<mfdk_x>() - 8usize];
    ["Offset of field: mfdk_x::struct_size"]
        [::std::mem::offset_of!(mfdk_x, struct_size) - 0usize];
    ["Offset of field: mfdk_x::flag"][::std::mem::offset_of!(mfdk_x, flag) - 4usize];
};
unsafe extern "C" {
    pub fn mfdk_f(x: *const mfdk_x) -> u32;
}
"""


def bumped(text: str) -> str:
    return text.replace("MFDK_ABI_MINOR: u32 = 1", "MFDK_ABI_MINOR: u32 = 2")


def grown(member: str, offset: int, size: int) -> str:
    return bumped(
        BASE.replace("    pub flag: bool,\n", f"    pub flag: bool,\n    pub {member}: u32,\n")
        .replace("- 8usize", f"- {size}usize")
        .replace(
            "};\nunsafe",
            f'    ["Offset of field: mfdk_x::{member}"]'
            f"[::std::mem::offset_of!(mfdk_x, {member}) - {offset}usize];\n}};\nunsafe",
        )
    )


class AbiLayoutTest(unittest.TestCase):
    def test_the_committed_bindings_keep_their_own_layout(self):
        text = BINDINGS.read_text()
        self.assertEqual(breaks(text, text), [])

    # A parse that finds nothing would pass every change.
    def test_the_parse_finds_each_struct_with_a_size_and_its_offsets(self):
        text = BINDINGS.read_text()
        structs = layout(text)["structs"]
        named = re.findall(r"^pub struct (\w+) \{\n    pub ", text, re.M)
        self.assertGreater(len(named), 10)
        for name in named:
            self.assertIn("size", structs[name], name)
            self.assertTrue(structs[name]["members"], name)
            self.assertEqual(set(structs[name]["offsets"]), set(structs[name]["members"]), name)

    def test_a_member_past_the_base_size_grows_the_struct(self):
        self.assertEqual(breaks(BASE, grown("more", 8, 12)), [])

    def test_a_member_in_tail_padding_is_refused(self):
        found = breaks(BASE, grown("more", 5, 8))
        self.assertEqual(found, ["mfdk_x::more at 5 lies within the base size 8"])

    def test_a_moved_or_retyped_member_is_refused(self):
        moved = BASE.replace("flag) - 4usize", "flag) - 6usize")
        retyped = BASE.replace("pub flag: bool", "pub flag: u8")
        for new in (moved, retyped):
            self.assertEqual(breaks(BASE, new), ["mfdk_x::flag changed its type or offset"])

    def test_growth_raises_the_minor(self):
        more = BASE.replace("pub const MFDK_OK", "pub const MFDK_MORE: u32 = 9;\npub const MFDK_OK")
        added = BASE.replace("    pub fn mfdk_f", "    pub fn mfdk_g();\n    pub fn mfdk_f")
        member = grown("more", 8, 12).replace("MFDK_ABI_MINOR: u32 = 2", "MFDK_ABI_MINOR: u32 = 1")
        for new in (more, added, member):
            grew = ["the layout grew, so MFDK_ABI_MINOR rises above 1"]
            self.assertEqual(breaks(BASE, new), grew)
            self.assertEqual(breaks(BASE, bumped(new)), [])

    # A struct of REDEFINED changes once, at its minor; every other struct,
    # and itself after that, only grows.
    def test_a_redefined_struct_changes_at_its_minor_alone(self):
        def at(minor, text, name="mfdk_command_desc"):
            return text.replace("mfdk_x", name).replace("MINOR: u32 = 1;", f"MINOR: u32 = {minor};")

        moved = BASE.replace("flag) - 4usize", "flag) - 5usize")
        self.assertEqual(breaks(at(11, BASE), at(12, moved)), [])
        self.assertTrue(breaks(at(12, BASE), at(13, moved)))
        self.assertTrue(breaks(at(11, BASE, "mfdk_x"), at(12, moved, "mfdk_x")))

    def test_the_minor_never_falls(self):
        fell = BASE.replace("MFDK_ABI_MINOR: u32 = 1", "MFDK_ABI_MINOR: u32 = 0")
        self.assertEqual(breaks(BASE, fell), ["MFDK_ABI_MINOR fell from 1 to 0"])
        self.assertEqual(breaks(BASE, bumped(BASE)), [])

    def test_a_renumbered_constant_or_changed_function_is_refused(self):
        self.assertTrue(breaks(BASE, BASE.replace("MFDK_OK: u32 = 0", "MFDK_OK: u32 = 1")))
        self.assertTrue(breaks(BASE, BASE.replace("-> u32;", "-> i32;")))
        self.assertTrue(breaks(BASE, BASE.replace("mfdk_kind = u32", "mfdk_kind = u64")))
        self.assertTrue(breaks(BASE, BASE.replace("pub fn mfdk_f", "pub fn mfdk_g")))


if __name__ == "__main__":
    unittest.main()
