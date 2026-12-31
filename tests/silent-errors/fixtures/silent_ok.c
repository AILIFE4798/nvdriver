static int markers(bool cond)
{
	if (cond) /* silent-ok: the caller logs this timeout */
		return -ETIMEDOUT;
	(void)kms_rm_alloc(1); /* silent-ok: object is optional */
	(void)kms_rm_alloc(2); /* silent-ok: */ /* expect R2 */
	/* silent-ok: one marker suppresses one finding */
	(void)kms_rm_alloc(3); (void)kms_rm_alloc(4); /* expect R2 */
	const char *s = "silent-ok: a string is not a marker";
	(void)kms_rm_alloc(5); /* expect R2 */
	/* silent-ok: preceding marker belongs to the first of the next two */
	(void)kms_rm_alloc(6);
	(void)kms_rm_alloc(7); /* silent-ok: same-line marker belongs to the second */
	return 0;
}
