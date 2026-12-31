static void statuses_dropped(void)
{
	(void)kms_rm_alloc(1, 2, 3); /* expect R2 */
	(void)demo_status(1); /* expect R2 */
	(void) nv_rs_rmapi_free(1); /* expect R2 */
	if (1)
		(void)disp_rm_control(1); /* expect R2 */
	(void)kms_rm_free_handle(1); /* expect R2 */
	(void)(kms_rm_alloc(1)); /* expect R2 */
}
