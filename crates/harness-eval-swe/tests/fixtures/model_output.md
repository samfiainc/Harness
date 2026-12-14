I found the incorrect greeting and updated it without changing the public API.

```diff
diff --git a/src/greeting.py b/src/greeting.py
index 6f1a2b3..8c4d5e6 100644
--- a/src/greeting.py
+++ b/src/greeting.py
@@ -1,2 +1,2 @@
 def greeting(name):
-    return "Hello"
+    return f"Hello, {name}"
```

The existing tests should continue to pass.
