import unittest

from tools.check_workflow_policy import references_secrets, violations


class WorkflowPolicyTests(unittest.TestCase):
    def check(self, text):
        return violations("workflow.yml", text)

    def test_detects_each_violation(self):
        findings = self.check("""
on: [pull_request, pull_request_target]
env:
  TOKEN: "${{ secrets.TOKEN }}"
jobs:
  test:
    steps:
      - uses: actions/checkout@v4
""")
        self.assertEqual(len(findings), 5, findings)
        for rule in ("pull_request_target", "pull_request secrets", "missing timeout",
                     "unpinned action", "persist-credentials"):
            self.assertTrue(any(rule in item for item in findings), rule)

    def test_compliant_and_comments(self):
        self.assertEqual(self.check("""
# pull_request_target and secrets.TOKEN are not used
on: pull_request
jobs:
  test:
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567
        with:
          persist-credentials: false
      - uses: ./local/action
"""), [])

    def test_secrets_are_only_for_pull_request_workflows(self):
        self.assertEqual(self.check("""
on: push
jobs:
  test:
    timeout-minutes: 5
    steps:
      - run: echo "${{ secrets.TOKEN }}"
"""), [])

    def test_reusable_workflow_must_be_pinned(self):
        self.assertTrue(any("unpinned reusable workflow" in item for item in self.check("""
on: push
jobs:
  test:
    timeout-minutes: 5
    uses: owner/repo/.github/workflows/test.yml@main
""")))

    def test_bad_structure_fails(self):
        with self.assertRaises(ValueError):
            self.check("on: push\njobs: []")

    def test_expression_identifiers_and_large_unclosed_input(self):
        self.assertFalse(references_secrets("${{ contains(github.ref, 'secrets') }}"))
        self.assertFalse(references_secrets("${{ steps.scan.outputs.secrets }}"))
        self.assertFalse(references_secrets("${{ steps.scan.outputs.no-secrets }}"))
        self.assertFalse(references_secrets("${{ " * 20000))
        self.assertTrue(references_secrets("${{ toJSON(secrets) }}"))
        self.assertTrue(references_secrets("${{ format('{0}', toJSON(secrets)) }}"))
        self.assertTrue(references_secrets("${{ contains('${{ hello', toJSON(secrets)) }} don't"))
        self.assertFalse(references_secrets("${{ '${{ secrets }}' }}"))
        self.assertTrue(references_secrets("it's ${{ toJSON(secrets) }} and it's"))

    def test_alias_cycles_and_secret_forms(self):
        for secret in ("${{ secrets['TOKEN'] }}", "${{ secrets.TOKEN }}", "${{ toJSON(secrets) }}"):
            text = """
on: pull_request
jobs:
  test:
    timeout-minutes: 5
    env: {TOKEN: "%s"}
    steps: &steps [*steps]
""" % secret
            with self.assertRaises(ValueError):
                self.check(text)
            self.assertTrue(any("pull_request secrets" in finding for finding in self.check(
                text.replace("steps: &steps [*steps]", "steps: []")
            )))
        self.assertTrue(any("pull_request secrets" in finding for finding in self.check("""
on: pull_request
jobs:
  test:
    uses: owner/repo/workflow@0123456789abcdef0123456789abcdef01234567
    secrets: inherit
""")))


if __name__ == "__main__":
    unittest.main()
