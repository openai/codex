# Input

```json
{
  "type": "text",
  "children": [
    "Inline ",
    {"type": "code", "children": ["const ok = true"]},
    " code."
  ]
}
```

# Render(29,2) @ d5ea97885a1a3ff109439cca6bae3986ae140d2e8487b260623cd6ef893738cc

```
Inline const ok = true code.
```

## Styles

```
[
  {"at":[7,0],"text":"const ok = true","fg":"#63a8f8","bg":"#333333"}
]
```

# Render(22,3) at-code-boundary @ 0c6c3f9e50bb02e47257f6d52932f7d9f3d3210dbc2ebbd1f4992b02c743e9cd

```
Inline const ok = true
code.
```

## Styles

```
[
  {"at":[7,0],"text":"const ok = true","fg":"#63a8f8","bg":"#333333"}
]
```

# Render(21,3) below-code-boundary @ b22e1294078360f41443dd1a13ebcd21470c5ba82d70ddd286561c3effed805e

```
Inline const ok =
true code.
```

## Styles

```
[
  {"at":[7,0],"text":"const ok = ","fg":"#63a8f8","bg":"#333333"},
  {"at":[0,1],"text":"true","fg":"#63a8f8","bg":"#333333"}
]
```
