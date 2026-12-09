# Input

```json
{
  "type": "text",
  "props": {"italic": true, "underline": true, "color": "yellow"},
  "children": [
    "Decorated 12345"
  ]
}
```

# Render(15,2) @ 411aa96bb39abddadb68fedcf8cbe474ed63c2c09abdcc5477bb3d0761aec5ff

```
Decorated 12345
```

## Styles

```
[
  {"at":[0,0],"text":"Decorated 12345","fg":"yellow","modifiers":["ITALIC","UNDERLINED"]}
]
```

# Render(14,3) one-short @ fed638ddd5094cfc508edaaf663d695875fbf5e1f2797711121aa206cd0d3b78

```
Decorated
12345
```

## Styles

```
[
  {"at":[0,0],"text":"Decorated","fg":"yellow","modifiers":["ITALIC","UNDERLINED"]},
  {"at":[0,1],"text":"12345","fg":"yellow","modifiers":["ITALIC","UNDERLINED"]}
]
```
