# Input

```json
{
  "type": "link",
  "props": {"href": "https://example.com/"},
  "children": [
    {"type": "text", "props": {"maxLines": 1}, "children": ["a界\nb"]}
  ]
}
```

# Render(4,2) @ 5f7724f0616e0ee523f4f9d4fe0c86322b322cf2467ac3f8bf0af3c2a34b9471

```
a界…
```

## Styles

```
[
  {"at":[0,0],"text":"a界","modifiers":["UNDERLINED"],"href":"https://example.com/"},
  {"at":[3,0],"text":"…","modifiers":["UNDERLINED"]}
]
```

# Render(3,2) wide-glyph-clipped @ e513c2735e30633986fecb1af991537c298746b4ca3e06d6d4d0af36f382edc1

```
a…
```

## Styles

```
[
  {"at":[0,0],"text":"a","modifiers":["UNDERLINED"],"href":"https://example.com/"},
  {"at":[1,0],"text":"…","modifiers":["UNDERLINED"]}
]
```
