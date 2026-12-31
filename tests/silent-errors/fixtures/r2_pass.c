static void statuses_kept(void)
{
	u32 st;

	(void)nv_rs_gpu_nice_set_policy(nv_rs_rmapi_state, 1);
	(void)memset_helper(0);
	st = kms_rm_control(1, 2, 3);
	NV_RS_CHECK(demo, kms_rm_free_status(1, 2, 3));
	if (st)
		kms_fail(0, "control 0x%x", st);
}
