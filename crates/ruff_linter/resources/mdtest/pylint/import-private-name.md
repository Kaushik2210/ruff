# `import-private-name` (`PLC2701`)

```toml
lint.preview = true
lint.select = ["PLC2701"]
```

## Private names in dotted imports

Ruff reports private components of a dotted import, including when the import
binds the root package.

```py
# error: [import-private-name] "Private name import `_pytest`"
import _pytest.outcomes

# error: [import-private-name] "Private name import `_backend` from external module `package`"
import package._backend

import public_package.api
```

## Imports used only in annotations

```py
import _typing.models


def load() -> _typing.models.Record: ...
```
