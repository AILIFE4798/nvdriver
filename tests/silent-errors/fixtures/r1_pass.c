/* R1 sites that are all reported. */
#include <linux/completion.h>

static int wait_reported(struct completion *c, wait_queue_head_t *wq, bool cond)
{
	unsigned long left;
	int err = 0;

	left = wait_for_completion_timeout(c,
					   msecs_to_jiffies(5000));
	if (left == 0) {
		pr_warn("demo: completion timed out\n");
		return -ETIMEDOUT;
	}
	if (!wait_event_timeout(*wq, cond, 10))
		return NV_RS_FAIL(demo, -ETIMEDOUT, "event wait expired");
	if (NV_RS_WAIT_TIMEOUT(demo, !wait_event_timeout(*wq, cond, 10), 10, "wrapped"))
		return -EIO;
	if (err)
		return kms_fail(-ETIMEDOUT, "alias");
	while (!wait_event_timeout(*wq, cond, HZ))
		dev_warn(NULL, "still waiting\n");
	if (cond) {
		nv_rs_trace_fail(demo, -ETIMEDOUT, "traced");
		err = -ETIMEDOUT;
	}
	/* return -ETIMEDOUT; is only a comment */
	pr_info("return -ETIMEDOUT in a string\n");
	if (err == -ETIMEDOUT || err != -ETIMEDOUT)
		err = 0;
	schedule_timeout(1);
	return err;
}

static int poll_success_first(void __iomem *reg)
{
	u32 v;
	int ret;

	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (!ret)
		return 0;
	return NV_RS_FAIL(demo, ret, "bit 0 never set");
}

#if defined(A)
static int conditional(void) {
#else
static int conditional(int x) {
#endif
	return 0;
}

#ifdef COMP
static int split_header(void) {
#endif
#ifndef COMP
static int split_header(int x) {
#endif
	return 0;
}

static int poll_sizeof(void __iomem *reg)
{
	u32 v;
	int ret;

	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (sizeof(ret) == sizeof(int))
		return 0;
	return ret;
}

static int block_local(wait_queue_head_t *wq, bool enabled, bool ready)
{
	int ret = 0;

	if (enabled) {
		long ret = wait_event_timeout(*wq, ready, HZ);

		(void)ret;
	}
	if (!ret)
		return -EIO;
	return 0;
}

static int grouped_timeout_compare(int rc)
{
	if (rc == (-ETIMEDOUT))
		return 0;
	return rc;
}

static int poll_grouped_or(void __iomem *reg, bool debug)
{
	u32 v;
	int ret;

	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if ((ret || debug))
		return NV_RS_FAIL(demo, ret, "bit 0 never set");
	return 0;
}

/* `!ret || debug` always runs on expiry, so the later silent test is the same site. */
static int wait_or_already_reported(wait_queue_head_t *wq, bool cond, bool debug)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (!ret || debug) {
		pr_warn("demo: expired\n");
	}
	if (!ret)
		return -EIO;
	return 0;
}

/* Past an unconditional write the variable no longer holds the wait result. */
static int reassigned(wait_queue_head_t *wq, bool cond, bool cancel)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		ret = 0;
		if (!ret)
			return -EINTR;
	}
	ret = 0;
	if (!ret)
		return -EIO;
	return 0;
}

/* A member that shares the local's name is another value. */
static int member_compare(wait_queue_head_t *wq, void __iomem *reg, struct demo_state *state,
			  struct demo_state other, bool cond)
{
	u32 v;
	long ret = wait_event_timeout(*wq, cond, HZ);
	int rc;

	if (state->ret == 0 || other.ret <= 0)
		return -EIO;
	rc = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (state->rc != 0 || other.rc < 0)
		return -EIO;
	return ret ? 0 : rc;
}

/* The handler shares the wait's block, so it covers the later test. */
static int handled_beside_wait(wait_queue_head_t *wq, bool cond, bool enabled)
{
	long ret = 1;

	if (enabled) {
		ret = wait_event_timeout(*wq, cond, HZ);
		if (!ret)
			pr_warn("demo: expired\n");
	}
	if (!ret)
		return -EIO;
	return 0;
}

static int negated_success(wait_queue_head_t *wq, bool cond)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (!(ret == 0))
		return 0;
	return NV_RS_FAIL(demo, -EIO, "expired");
}

static int assigned_and_reported(wait_queue_head_t *wq, bool cond)
{
	long ret;

	if (!(ret = wait_event_timeout(*wq, cond, HZ)))
		pr_warn("demo: expired\n");
	if (!ret)
		return -EIO;
	return 0;
}

/* The comma ends the operand that `debug` guards: the write always runs. */
int write_after_comma(int debug)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	debug && touch(), ret = 1;
	if (!ret)
		return -EIO;
	return 0;
}

/* The same after a complete conditional expression. */
int write_after_conditional(int debug)
{
	long ret = wait_event_timeout(wq, ready, HZ);

	debug ? touch() : 0, ret = 1;
	if (!ret)
		return -EIO;
	return 0;
}
