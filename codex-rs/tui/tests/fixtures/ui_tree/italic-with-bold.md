# Input

```json
{
  "type": "text",
  "children": [
    "Italic can wrap ",
    {"type": "italic", "children": [{"type": "bold", "children": ["bold children"]}]},
    "."
  ]
}
```

# Render(31,2) @ 958fd38b4a1e390db79321d01fab9d813c0d3200862802eca3632e96c6193e39

```
Italic can wrap bold children.
```

## Styles

```
[
  {"at":[16,0],"text":"bold children","modifiers":["BOLD","ITALIC"]}
]
```

# Render(20,3) at-word-boundary @ b7ca406e60d6104f53f136b37acd804872595c459458fd647ab8ce563d0d0c5c

```
Italic can wrap bold
children.
```

## Styles

```
[
  {"at":[16,0],"text":"bold","modifiers":["BOLD","ITALIC"]},
  {"at":[0,1],"text":"children","modifiers":["BOLD","ITALIC"]}
]
```

# Render(19,3) below-word-boundary @ 57522ed24f01e6ee6e9c188bc2e720e53810a2d83068872651a179e343946f07

```
Italic can wrap
bold children.
```

## Styles

```
[
  {"at":[0,1],"text":"bold children","modifiers":["BOLD","ITALIC"]}
]
```
