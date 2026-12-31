static void kms_rm_free(u32 h_root, u32 h_parent, u32 h_old)
{
	NV_RS_CHECK(demo, kms_rm_free_status(h_root, h_parent, h_old));
}

static void forward(u32 x)
{
	helper(x);
}
