// SPDX-License-Identifier: AGPL-3.0-or-later
// bridge-1 fixture: dlopen()ed by atl_jni_test.c; exports one symbol.
__attribute__((visibility("default")))
int atl_sibling_answer(void)
{
    return 42;
}
