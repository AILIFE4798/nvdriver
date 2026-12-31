/* Every line marked with an expectation comment is a silent timeout. */
static int wait_silent(struct completion *c, wait_queue_head_t *wq, bool cond)
{
	unsigned long left;
	int rc = 0;

	pr_warn("demo: an unrelated report earlier in the block\n");
	left = wait_for_completion_timeout(c, msecs_to_jiffies(5000));
	if (left == 0) /* expect R1 */
		return -ETIMEDOUT;
	if (cond)
		return -ETIMEDOUT; /* expect R1 */
	while (!wait_event_timeout(*wq, /* expect R1 */
				   cond, HZ)) {
		cpu_relax();
	}
	if (cond) {
		if (rc) {
			pr_err("a report in a nested block does not count\n");
		}
		rc = -ETIMEDOUT; /* expect R1 */
		goto out;
	}
	if (cond) {
		if (rc)
			pr_err("a report in a braceless child does not count either\n");
		rc = -ETIMEDOUT; /* expect R1 */
		goto out;
	}
	left = wait_event_interruptible_timeout(*wq, cond, HZ);
	if (left <= 0) /* expect R1 */
		return -EINTR;
	left = wait_event_interruptible_timeout(*wq, cond, HZ);
	if ((long)left < 0)
		return -EINTR;
	if (!left) /* expect R1 */
		return -EIO;
out:
	return rc;
}

static int poll_silent(void __iomem *reg)
{
	u32 v;
	int ret;

	ret = readx_poll_timeout(readl, reg, v, v & 1, 10, 1000);
	if (ret == -ETIMEDOUT) /* expect R1 */
		return -EIO;
	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (ret) /* expect R1 */
		return ret;
	return 0;
}

static int alternate_branch(void)
{
#ifdef NV_RS_HOST_FIXTURE
	return 0;
#else
	return -ETIMEDOUT; /* expect R1 */
#endif
}

struct demo_state {
	long ret;
};

/* Writes that leave the wait result in place on some path keep it tracked. */
static int still_tracked(wait_queue_head_t *wq, struct demo_state *state, bool cond, bool cancel)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	state->ret = 0;
	if (!ret) /* expect R1 */
		return -EIO;
	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		ret = -EINTR;
		return ret;
	}
	if (cancel)
		ret = 1;
	if (!ret) /* expect R1 */
		return -EIO;
	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		long ret = 1;

		if (!ret)
			return -EINVAL;
	}
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

static int outer_assign(wait_queue_head_t *wq, bool cond, bool enabled)
{
	long ret = 1;

	if (enabled) {
		ret = wait_event_timeout(*wq, cond, HZ);
	}
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

static int parenthesized_timeout(bool cond)
{
	int rc = 0;

	if (cond)
		return (-ETIMEDOUT); /* expect R1 */
	rc = (-ETIMEDOUT); /* expect R1 */
	return rc;
}

static int bypassable_first(wait_queue_head_t *wq, bool cond, bool debug)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (!ret && debug) {
		pr_warn("demo: expired\n");
	}
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

static int poll_grouped_or_silent(void __iomem *reg, bool debug)
{
	u32 v;
	int ret;

	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if ((ret || debug)) /* expect R1 */
		return -EIO;
	return 0;
}

/* On expiry with `debug` false the warning does not run. */
static int negated_test(wait_queue_head_t *wq, bool cond, bool debug)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (!(ret == 0) || debug)
		pr_warn("demo: progress\n");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* Only the A && !B build has this return. */
static int nested_arms(void)
{
#if defined(NESTED_A)
#if defined(NESTED_B)
	return 0;
#else
	return -ETIMEDOUT; /* expect R1 */
#endif
#else
	return 0;
#endif
}

static int nested_report(wait_queue_head_t *wq, bool cond, bool debug)
{
	if (!wait_event_timeout(*wq, cond, HZ)) /* expect R1 */
		if (debug)
			pr_warn("demo: expired\n");
	if (!wait_event_timeout(*wq, cond, HZ)) /* expect R1 */
		if (debug) {
			pr_warn("demo: expired\n");
		}
	return 0;
}

static int guarded_handler(wait_queue_head_t *wq, bool cond, bool debug)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (debug) {
		if (!ret) {
			pr_warn("demo: expired\n");
		}
	}
	if (!ret) /* expect R1 */
		return -EIO;
	ret = wait_event_timeout(*wq, cond, HZ);
	if (debug)
		if (!ret)
			pr_warn("demo: expired\n");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* The first test is for a signal, so the wait result stays tracked. */
static int assigned_in_condition(wait_queue_head_t *wq, bool cond)
{
	long ret;

	if ((ret = wait_event_interruptible_timeout(*wq, cond, HZ)) < 0)
		return ret;
	if (!ret) /* expect R1 */
		return -EIO;
	if ((ret = wait_event_timeout(*wq, cond, HZ)) == 0) /* expect R1 */
		return -EIO;
	return 0;
}

/* Two unrelated guards: the report is compiled without the timeout and the timeout without the report. */
int unrelated_guards(void)
{
#if defined(A)
	pr_warn("enabled\n");
#else
	;
#endif
#if defined(B)
	return -ETIMEDOUT; /* expect R1 */
#else
	return 0;
#endif
}

int spliced_comment(void)
{
	if (!wait_event_timeout(wq, ready, HZ)) { /* expect R1 */ // note \
		pr_warn("expired");
		return -ETIMEDOUT;
	}
	return 0;
}

int bypassable_report(int debug)
{
	long ret;

	if (!(ret = wait_event_timeout(wq, ready, HZ)) && debug)
		pr_warn("expired\n");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* The write in the condition is skipped when `debug` is false. */
int short_circuit_write(int debug)
{
	long ret;

	ret = wait_event_timeout(wq, ready, HZ);
	if (debug && (ret = 1))
		return -EINTR;
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* `!!ret` and `!ret == 0` report the success, not the expiry. */
int double_negation_reports_success(void)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	if (!!ret)
		pr_info("completed");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

int negation_compared_reports_success(void)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	if (!ret == 0)
		pr_info("completed");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* The write may not run, so `ret` can still be the expired wait. */
int short_circuit_statement(int debug)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	debug && (ret = 1);
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* A comma inside the guarded operand does not make the write run. */
int short_circuit_comma(int debug)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	debug && (touch(), ret = 1);
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* The comma belongs to the operand that `?` may skip. */
int conditional_comma(int debug)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	debug ? touch(), ret = 1 : 0;
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* A test of a member says nothing about the local of that name. */
int spaced_member_test(struct demo *state)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	if (state-> ret == 0)
		pr_warn("demo: member is zero\n");
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}

/* Nor does a write to one. */
int commented_member_write(struct demo *state)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	state-> /* the member */ ret = 1;
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}
