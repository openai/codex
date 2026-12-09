# Input

```json
{
  "type": "col",
  "props": {"gap": 1},
  "children": [
    {
      "type": "text",
      "children": [
        "See ",
        {
          "type": "link",
          "props": {"href": "https://example.com"},
          "children": [
            "reference ",
            {"type": "bold", "children": ["documentation"]}
          ]
        },
        " today."
      ]
    },
    {
      "type": "text",
      "children": [
        "hello world ",
        {
          "type": "link",
          "props": {"href": "https://example.com"},
          "children": [
            "hyperlink label label continuation"
          ]
        },
        " some other text"
      ]
    }
  ]
}
```

# Render(28,7) @ bcf546fb7bfe54e01b657ac862c8cf2f99f310dd22081580378f3253a13976b8

```
See reference documentation
today.

hello world hyperlink label
label continuation some
other text
```

## Styles

```
[
  {"at":[4,0],"text":"reference ","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[14,0],"text":"documentation","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com"},
  {"at":[12,3],"text":"hyperlink label","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,4],"text":"label continuation","modifiers":["UNDERLINED"],"href":"https://example.com"}
]
```

# Render(17,9) narrow @ cad262addfbb23e7cbe3e5872535e80d85bc3ea6f78770aab84bba97afa26e2e

```
See reference
documentation
today.

hello world
hyperlink label
label
continuation some
other text
```

## Styles

```
[
  {"at":[4,0],"text":"reference","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,1],"text":"documentation","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com"},
  {"at":[0,5],"text":"hyperlink label","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,6],"text":"label","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,7],"text":"continuation","modifiers":["UNDERLINED"],"href":"https://example.com"}
]
```

# Render(16,9) narrower @ 37affb7e89d7ade659261573232cde7f6c233370dd9e6ae55be3f5390aa08c83

```
See reference
documentation
today.

hello world
hyperlink label
label
continuation
some other text
```

## Styles

```
[
  {"at":[4,0],"text":"reference","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,1],"text":"documentation","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com"},
  {"at":[0,5],"text":"hyperlink label","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,6],"text":"label","modifiers":["UNDERLINED"],"href":"https://example.com"},
  {"at":[0,7],"text":"continuation","modifiers":["UNDERLINED"],"href":"https://example.com"}
]
```
