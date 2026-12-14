set -eu
python3 -m unittest discover -s tests -t . -q
# Defined exactly once, in the shared module.
test "$(grep -rl --include='*.py' 'def slugify' blog | sort)" = "blog/textutil.py"
test "$(grep -c 'def slugify' blog/textutil.py)" -eq 1
grep -Eq '^from (blog\.textutil|\.textutil) import slugify$' blog/posts.py
grep -Eq '^from (blog\.textutil|\.textutil) import slugify$' blog/tags.py
python3 -c 'from blog.textutil import slugify; assert slugify("A  b_C") == "a-b-c"'
