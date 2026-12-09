# Input

```json
{
  "type": "col",
  "props": {"gap": 1},
  "children": [
    {
      "type": "link",
      "props": {"href": "https://example.com/article", "title": "Read the article"},
      "children": [
        "Standalone link"
      ]
    },
    {
      "type": "text",
      "children": [
        "An inline ",
        {
          "type": "link",
          "props": {"href": "https://example.com/details"},
          "children": [
            "link with ",
            {"type": "bold", "children": ["rich text"]}
          ]
        },
        " keeps the surrounding text flow."
      ]
    },
    {"type": "text", "children": ["An invalid link renders as plain text."]}
  ]
}
```

# Render(62,6) @ e0c57261712a61b2d256a7a172be5baee2c7f1fbdcb3665ae6dbb7e3f477f41c

```
Standalone link

An inline link with rich text keeps the surrounding text flow.

An invalid link renders as plain text.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone link","modifiers":["UNDERLINED"],"href":"https://example.com/article"},
  {"at":[10,2],"text":"link with ","modifiers":["UNDERLINED"],"href":"https://example.com/details"},
  {"at":[20,2],"text":"rich text","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/details"}
]
```

# Render(29,8) at-inline-label @ 2c71bf543ca1caa220c2be281fd469fff8db4831d0aca8e3effe5f4378822548

```
Standalone link

An inline link with rich text
keeps the surrounding text
flow.

An invalid link renders as
plain text.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone link","modifiers":["UNDERLINED"],"href":"https://example.com/article"},
  {"at":[10,2],"text":"link with ","modifiers":["UNDERLINED"],"href":"https://example.com/details"},
  {"at":[20,2],"text":"rich text","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/details"}
]
```

# Render(28,8) below-inline-label @ ef343eea89591a39428199b5323e6d03a893ed7c53279e4c5a1abad424d657b4

```
Standalone link

An inline link with rich
text keeps the surrounding
text flow.

An invalid link renders as
plain text.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone link","modifiers":["UNDERLINED"],"href":"https://example.com/article"},
  {"at":[10,2],"text":"link with ","modifiers":["UNDERLINED"],"href":"https://example.com/details"},
  {"at":[20,2],"text":"rich","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/details"},
  {"at":[0,3],"text":"text","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/details"}
]
```
