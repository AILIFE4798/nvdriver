static void kms_rm_free(u32 h_root, u32 h_parent, /* expect R3 */
			u32 h_old)
{
	(void)kms_rm_free_status(h_root, h_parent, h_old);
}

static void other_wrapper(u32 x) /* expect R3 */
{
	(void)whatever(x, 1);
}

static void grouped_wrapper(u32 x) /* expect R3 */
{
	(void)(whatever(x, 1));
}
