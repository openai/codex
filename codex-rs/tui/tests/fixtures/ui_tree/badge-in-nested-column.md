# Input

```json
{
  "type": "col",
  "props": {"gap": 1},
  "children": [
    {
      "type": "col",
      "props": {"gap": 1},
      "children": [
        {"type": "text", "children": ["Inline column"]},
        {"type": "badge", "children": ["nested"]}
      ]
    }
  ]
}
```

# Render(13,4) @ 5e1af37f0497c72562f6b5487ed68016112aa776f0c46853ae146d699c532047

```
Inline column

 nested
```

## Styles

```
[
  {"at":[0,2],"text":" nested ","fg":"#989898","bg":"#2b2b2b"}
]
```

# Render(12,5) one-short @ 2b6678784b5efc8729b4647cfaba5f4b73207c78bc763070dad3d2b24abb53a3

```
Inline
column

 nested
```

## Styles

```
[
  {"at":[0,3],"text":" nested ","fg":"#989898","bg":"#2b2b2b"}
]
```
