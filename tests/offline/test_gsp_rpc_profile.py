"""tools/gsp_rpc_profile.py on synthetic trees: explicit member alignment, C integer constants and array bounds in
the layouts, handler bodies and structures read from the code (not from comments or literals), dispatch switch
cases the extractor cannot classify, and the RATS record size fallback."""
from pathlib import Path
import importlib.util
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("gsp_rpc_profile", ROOT / "tools/gsp_rpc_profile.py")
profile = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(profile)


def tree(tmp: Path, structures: str = "", kernel_gsp: str = "", headers: "dict | None" = None) -> Path:
    for relative, text in (("src/nvidia/generated/g_rpc-structures.h", structures),
                           ("src/nvidia/generated/g_sdk-structures.h", ""),
                           ("src/nvidia/inc/kernel/vgpu/rpc_headers.h", ""),
                           ("src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c", kernel_gsp),
                           *(headers or {}).items()):
        path = tmp / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return tmp


class LayoutAlignment(unittest.TestCase):
    def test_nv_align_bytes_moves_the_member_and_grows_the_structure(self):
        # As GCC lays out `NvU8 a; NvU32 __attribute__((aligned(8))) b;`: b at 8, sizeof 16 (not 4 and 8).
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_x_v01_00 {\n    NvU8 a;\n    NvU32 NV_ALIGN_BYTES(8) b;\n} rpc_x_v01_00;\n"
                "typedef struct rpc_y_v01_00 {\n    NvU8 a;\n    NvU32 b;\n} rpc_y_v01_00;\n")))
            x = layouts.layout("rpc_x_v01_00")
            self.assertEqual([(f["name"], f["offset"]) for f in x["fields"]], [("a", 0), ("b", 8)])
            self.assertEqual((x["bytes"], x["align"]), (16, 8))
            y = layouts.layout("rpc_y_v01_00")
            self.assertEqual([(f["name"], f["offset"]) for f in y["fields"]], [("a", 0), ("b", 4)])
            self.assertEqual(y["bytes"], 8)

    def test_an_annotation_it_cannot_read_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_z_v01_00 {\n    NvU8 a;\n    NvU32 __attribute__((aligned(8))) b;\n"
                "} rpc_z_v01_00;\n")))
            with self.assertRaises(KeyError):
                layouts.layout("rpc_z_v01_00")


class LayoutBounds(unittest.TestCase):
    def test_an_octal_bound_is_read_as_c_reads_it(self):
        # `NvU8 b[010]` has 8 elements, and so does a bound defined as 010
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_o_v01_00 {\n    NvU8 b[010];\n    NvU8 c[N_OCT];\n    NvU8 d;\n} rpc_o_v01_00;\n"),
                headers={"src/nvidia/inc/bounds.h": "#define N_OCT 010\n"}))
            o = layouts.layout("rpc_o_v01_00")
            self.assertEqual([(f["name"], f["offset"], f["count"]) for f in o["fields"]],
                             [("b", 0, 8), ("c", 8, 8), ("d", 16, 1)])

    def test_a_bound_defined_twice_with_different_values_is_refused(self):
        # one of them may be in a branch the compiler skips (`#if 0`); the extractor does not evaluate #if
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_b_v01_00 {\n    NvU32 v[N_BOUND];\n} rpc_b_v01_00;\n"),
                headers={"src/nvidia/inc/bounds.h": "#if 0\n#define N_BOUND 16\n#else\n#define N_BOUND 32\n#endif\n"}))
            with self.assertRaises(KeyError):
                layouts.layout("rpc_b_v01_00")

    def test_a_bound_defined_twice_with_the_same_value_is_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_s_v01_00 {\n    NvU32 v[N_SAME];\n} rpc_s_v01_00;\n"),
                headers={"src/nvidia/inc/a.h": "#define N_SAME 4\n", "src/nvidia/inc/b.h": "#define N_SAME 0x4\n"}))
            self.assertEqual(layouts.layout("rpc_s_v01_00")["bytes"], 16)

    def test_a_bound_also_defined_as_an_expression_is_refused(self):
        # the active definition may be the one it cannot evaluate: reading 4 here would put `tail` at 4, not 16
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_e_v01_00 {\n    NvU8 values[N_EXPR];\n    NvU8 tail;\n} rpc_e_v01_00;\n"),
                headers={"src/nvidia/inc/bounds.h": "#if 0\n#define N_EXPR 4\n#else\n#define N_EXPR (8 + 8)\n#endif\n"}))
            with self.assertRaises(KeyError):
                layouts.layout("rpc_e_v01_00")

    def test_a_bound_defined_as_an_alias_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_a_v01_00 {\n    NvU8 values[N_ALIAS];\n} rpc_a_v01_00;\n"),
                headers={"src/nvidia/inc/bounds.h": "#define N_REAL 8\n#define N_ALIAS N_REAL\n"}))
            with self.assertRaises(KeyError):
                layouts.layout("rpc_a_v01_00")

    def test_a_function_like_macro_of_the_same_name_is_not_a_definition_of_the_bound(self):
        with tempfile.TemporaryDirectory() as tmp:
            layouts = profile.Layouts(tree(Path(tmp), structures=(
                "typedef struct rpc_f_v01_00 {\n    NvU8 values[N_FN];\n} rpc_f_v01_00;\n"),
                headers={"src/nvidia/inc/a.h": "#define N_FN 8\n", "src/nvidia/inc/b.h": "#define N_FN(x) ((x) + 1)\n"}))
            self.assertEqual(layouts.layout("rpc_f_v01_00")["bytes"], 8)


HANDLERS = """
static void
_kgspRpcPostEvent(OBJGPU *pGpu, OBJRPC *pRpc)
{
    rpc_post_event_v17_00 *rpc_params = &rpc_message->post_event_v17_00;
}
"""


def switch(case_post_event: str) -> str:
    return HANDLERS + """
static NV_STATUS
_kgspProcessRpcEvent(OBJGPU *pGpu, OBJRPC *pRpc)
{
    NV_STATUS nvStatus = NV_OK;
    switch (event)
    {
""" + case_post_event + """
        case NV_VGPU_MSG_EVENT_GSP_INIT_DONE:   // Handled by _kgspRpcRecvPoll.
        default:
            break;
    }
    return nvStatus;
}
"""


class DispatchCases(unittest.TestCase):
    def test_an_immediate_handler_call_is_extracted(self):
        with tempfile.TemporaryDirectory() as tmp:
            out, _ = profile.dispatch(tree(Path(tmp), kernel_gsp=switch(
                "        case NV_VGPU_MSG_EVENT_POST_EVENT:\n            _kgspRpcPostEvent(pGpu, pRpc);\n"
                "            break;\n")))
            self.assertEqual([(d["event"], d["handler"], d["structure"]) for d in out],
                             [("POST_EVENT", "_kgspRpcPostEvent", "rpc_post_event_v17_00"),
                              ("GSP_INIT_DONE", None, None)])

    def test_a_brace_in_a_literal_does_not_end_the_handler_body(self):
        # the statement after the log call is part of the body, so a change to it changes the digest
        handler = ('static void\n_kgspRpcX(OBJGPU *pGpu, OBJRPC *pRpc)\n{\n    NV_PRINTF(LEVEL_INFO, "}\\n");\n'
                   '    rpc_post_event_v17_00 *rpc_params = 0;\n    %s;\n}\n')
        one = profile.function_body("_kgspRpcX", handler % "a()")
        self.assertTrue(one.endswith("a();\n}"))
        self.assertNotEqual(profile.digest(one), profile.digest(profile.function_body("_kgspRpcX", handler % "b()")))

    def test_the_structure_is_the_one_the_code_reads(self):
        # an older version named in a comment does not win over the RPC_PARAMS the handler uses
        with tempfile.TemporaryDirectory() as tmp:
            out, _ = profile.dispatch(tree(Path(tmp), kernel_gsp=switch(
                "        case NV_VGPU_MSG_EVENT_POST_EVENT:\n            _kgspRpcPostEvent2(pGpu, pRpc);\n"
                "            break;\n").replace(HANDLERS, """
static void
_kgspRpcPostEvent2(OBJGPU *pGpu, OBJRPC *pRpc)
{
    // was: rpc_post_event_v17_00 *rpc_params
    NvU32 n = RPC_PARAMS(post_event, _v18_00)->notifyIndex;
}
""")))
            self.assertEqual(out[0]["structure"], "rpc_post_event_v18_00")

    def test_a_comment_does_not_make_a_case_handlerless(self):
        # the braced case is still unclassified with a comment after its label
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(SystemExit):
            profile.dispatch(tree(Path(tmp), kernel_gsp=switch(
                "        case NV_VGPU_MSG_EVENT_POST_EVENT: // Post the notification\n        {\n"
                "            _kgspRpcPostEvent(pGpu, pRpc);\n            break;\n        }\n")))

    def test_a_label_falling_through_to_another_case_is_not_handlerless(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(SystemExit):
            profile.dispatch(tree(Path(tmp), kernel_gsp=switch(
                "        case NV_VGPU_MSG_EVENT_RC_TRIGGERED:\n        case NV_VGPU_MSG_EVENT_POST_EVENT:\n"
                "            _kgspRpcPostEvent(pGpu, pRpc);\n            break;\n")))

    def test_a_case_it_cannot_classify_stops_the_extraction(self):
        # A braced case would otherwise drop POST_EVENT from the profile without a word.
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit):
                profile.dispatch(tree(Path(tmp), kernel_gsp=switch(
                    "        case NV_VGPU_MSG_EVENT_POST_EVENT:\n        {\n            _kgspRpcPostEvent(pGpu, pRpc);\n"
                    "            break;\n        }\n")))


class RatsRecordSize(unittest.TestCase):
    def rats(self, record: str) -> Path:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(__import__("shutil").rmtree, tmp)
        return tree(tmp, headers={"src/common/sdk/nvidia/inc/class/cl90cdtrace.h": record})

    def test_the_fallback_rounds_to_the_largest_member(self):
        # natural alignment: one NvU32 is 4 bytes, not 8
        t = self.rats("typedef struct REC_V9 {\n    NvU32 a;\n} REC_V9;\n#define REC REC_V9\n")
        self.assertEqual(profile.rats_record_bytes(t, "REC"), 4)
        t = self.rats("typedef struct REC_V9 {\n    NvU64 a;\n    NvU32 b;\n} REC_V9;\n")
        self.assertEqual(profile.rats_record_bytes(t, "REC_V9"), 16)

    def test_a_stated_size_wins(self):
        t = self.rats("typedef struct REC_V9 {\n    NvU32 a;\n} REC_V9;\n#define NV_RATS_RECORD_SIZE_V9 24\n")
        self.assertEqual(profile.rats_record_bytes(t, "REC_V9"), 24)

    def test_a_declaration_it_cannot_read_is_refused(self):
        t = self.rats("typedef struct REC_V9 {\n    NvU32 a, b;\n} REC_V9;\n")
        with self.assertRaises(SystemExit):
            profile.rats_record_bytes(t, "REC_V9")


if __name__ == "__main__":
    unittest.main()
