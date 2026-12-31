# SPDX-License-Identifier: MIT
# Print every line after the first occurrence of LOG_ANCHOR.
#
# The anchor goes through ENVIRON because awk -v decodes backslash escapes
# (\t, \\, ...), which would silently change a kernel line that contains one.
# A missing anchor exits 3 so the caller marks the window incomplete instead of
# printing the whole log and calling it complete.
{ lines[NR] = $0 }
!found && $0 == ENVIRON["LOG_ANCHOR"] { found = 1; last = NR }
END {
    if (!found)
        exit 3
    for (i = last + 1; i <= NR; i++)
        print lines[i]
}
