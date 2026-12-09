# Input

```json
{
  "type": "col",
  "props": {"gap": 1},
  "children": [
    {
      "type": "text",
      "props": {"color": "primary", "weight": "bold"},
      "children": [
        "Primary text"
      ]
    },
    {
      "type": "text",
      "props": {"color": "#777777", "maxLines": 1},
      "children": [
        "Secondary smaller clamped text with a fixed width."
      ]
    }
  ]
}
```

# Render(31,4) @ 711f788c70f509d9101cc8d77b56232969631ec85176d128ab22f27e766dd48c

```
Primary text

Secondary smaller clamped text…
```

## Styles

```
[
  {"at":[0,0],"text":"Primary text","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Secondary smaller clamped text…","fg":"#777777"}
]
```

# Render(18,4) fits-second-word @ 9ada21e8b60409f1b5a4d66d2ea406ab11d70b07d91709f2e40c83f3dc828c5b

```
Primary text

Secondary smaller…
```

## Styles

```
[
  {"at":[0,0],"text":"Primary text","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Secondary smaller…","fg":"#777777"}
]
```

# Render(17,4) omits-second-word @ 38f567517852e9168c65378d57b08d31adf80942ff24b208ca02bd261db653e6

```
Primary text

Secondary smalle…
```

## Styles

```
[
  {"at":[0,0],"text":"Primary text","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Secondary smalle…","fg":"#777777"}
]
```
